use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use crate::cargo;
use crate::ci_resolution::{
    CiBackend, CiCliOverrides, CiInference, ResolvedCiInputs, WorkflowSnapshot,
};
use crate::cli::{
    ChocolateyOverridesArgs, CiProvider, CrowWorkflowFormat, HomebrewOverridesArgs, InitCiCommand,
    Platform, Runtime, RuntimeChoice, ScoopOverridesArgs,
};
use crate::commands::upgrade;
use crate::config::{
    CodebergPagesConfig, NixBuildConfig, ProjectConfig, ResolvedChocolatey, ResolvedCodebergPages,
    ResolvedHomebrew, ResolvedJetbrains, ResolvedScoop, ResolvedVscode,
};
use crate::packaging_common::validate_download_repo;
use crate::pages_infer::{
    infer_pages_canonical_domain, infer_pages_deploy_app, infer_pages_repo,
    infer_pages_site_output, infer_pages_source_branch, infer_pages_token_secret,
};
use crate::project;
use crate::python;
use crate::registry::{self, FeatureStatus};
use crate::release_trust::{self, TrustOverrides};
use crate::render::ci::{
    self, ChocolateyOptions, CiOptions, CodebergPagesOptions, HomebrewOptions, HomebrewPlatformSet,
    OMNIX_REF_DEFAULT, OmCiMode, ScoopOptions, SelfCheckOptions,
};
use crate::user_config::{ResolvedRunner, UserConfig, validate_runner_label};

#[expect(
    clippy::needless_pass_by_value,
    reason = "Keep the public command entry point's owned argument API"
)]
pub fn run(command: InitCiCommand) -> Result<()> {
    if let (Some(strategy), Some(coordinated)) =
        (command.publish_strategy, command.coordinated_publish)
    {
        let legacy = if coordinated {
            crate::config::PublishStrategy::Coordinated
        } else {
            crate::config::PublishStrategy::Members
        };
        if strategy != legacy {
            bail!("--publish-strategy conflicts with --coordinated-publish");
        }
    }
    if command.publish_strategy == Some(crate::config::PublishStrategy::ReleasePlz)
        && let Some(platform) = command.platform
    {
        crate::render::release_plz::validate_backend(
            command.ci_provider.unwrap_or(CiProvider::Actions),
            platform,
        )?;
    }
    if !command.review_only
        && !command.prebuild_only
        && !command.pages_only
        && let Ok(root) = workflow_workspace_root()
        && let Some(qualifier) = ProjectConfig::load(&root)?.ci.qualified_by
    {
        if command.primary_only
            || command.plan_json
            || command.publish_crates == Some(true)
            || command.with_vscode
            || command.with_jetbrains
            || command.with_homebrew
            || command.with_chocolatey
            || command.with_scoop
            || command.with_artifacts == Some(true)
            || command.with_pypi_publish == Some(true)
        {
            bail!(
                "[ci].qualified_by = {qualifier:?} delegates qualification; --primary-only, --plan-json, --publish-crates, --with-vscode, --with-jetbrains, --with-homebrew, --with-chocolatey, --with-scoop, --with-artifacts and --with-pypi-publish are not supported"
            );
        }
        return run_pages_only(&command);
    }
    if let Some(root) = crate::monorepo::find_root(&std::env::current_dir()?)?
        && !command.review_only
        && !command.prebuild_only
        && !command.pages_only
    {
        let config = crate::monorepo::ci::resolve_config(&root, &command)?;
        let files =
            crate::monorepo::ci::files(&root, &config, !command.primary_only, !command.plan_json)?;
        reconcile_ci_files(
            &root,
            files,
            "Monorepo CI drift; run simit init ci",
            &command,
            Some(&config.ci),
        )?;
        if !command.check
            && !command.primary_only
            && !command.plan_json
            && ProjectConfig::can_persist_ci(&root)?
        {
            ProjectConfig::write_ci(&root, &config.ci)?;
        }
        return Ok(());
    }
    if command.review_only {
        if command.platform.is_some_and(|p| p != Platform::Github)
            || command
                .ci_provider
                .is_some_and(|p| p != CiProvider::Actions)
        {
            bail!("repository review workflows require GitHub Actions");
        }
        let root = std::env::current_dir()?;
        let config = ProjectConfig::load(&root)?;
        let review = config
            .review
            .as_ref()
            .context("--review-only requires [review] configuration")?;
        crate::review::generation::run(&root, review, command.check, command.diff)?;
        return Ok(());
    }
    if command.prebuild_only {
        return run_prebuild_only(&command);
    }
    if command.pages_only {
        return run_pages_only(&command);
    }
    let current_dir = std::env::current_dir().context("reading current directory")?;
    if command.platform == Some(Platform::Gitlab) {
        return run_nix_only(&command);
    }
    if cargo::find_manifest(&current_dir).is_err() {
        if python::find_project_root(&current_dir).is_ok() {
            return run_python(&command);
        }
        if current_dir.join("flake.nix").is_file() {
            return run_nix_only(&command);
        }
    }

    let metadata = cargo::metadata_for_current_dir()?;
    let workspace_root = metadata.workspace_root.as_std_path();
    let cfg = ProjectConfig::load(workspace_root)?;
    if cfg.ci.nix_build.only {
        return run_nix_only_at(&command, workspace_root);
    }
    let provider = command
        .ci_provider
        .or(cfg.ci.provider)
        .unwrap_or(CiProvider::Actions);
    let platform = command
        .platform
        .or(cfg.ci.platform)
        .unwrap_or(Platform::Forgejo);
    let backend = CiBackend::from_parts(provider, platform)?;
    if command.publish_strategy.or(Some(cfg.ci.publish_strategy))
        == Some(crate::config::PublishStrategy::ReleasePlz)
    {
        crate::render::release_plz::validate_backend(provider, platform)?;
    }
    cfg.ci.validate_effective_backend(provider, platform)?;
    ci::custody::validate_backend(&cfg.ci, provider, platform)?;
    crate::render::workflow_templates::validate_backend(&cfg.ci, provider, platform)?;
    validate_review_policy_backend(&cfg, platform, provider)?;
    if platform == Platform::Gitlab {
        return run_nix_only(&command);
    }
    if backend.provider() == CiProvider::Crow {
        return run_crow(&command, &metadata, workspace_root, &cfg, platform);
    }
    let workflow_snapshots = workflow_snapshots_for_platform(workspace_root, platform)?;
    let inference = CiInference::from_workflows(&workflow_snapshots)?;
    let inferred_pages = if command.primary_only {
        None
    } else {
        infer_pages_from_workflows(
            workspace_root,
            platform,
            &cfg,
            &workflow_snapshots,
            command.pages_repo.as_deref(),
        )?
    };
    let mut cli_overrides = ci_cli_overrides(&command);
    let publishable_count = metadata
        .packages
        .iter()
        .filter(|p| metadata.workspace_members.contains(&p.id) && p.is_publishable_to_crates_io())
        .count();
    let binary_release = command.with_artifacts.unwrap_or(cfg.ci.with_artifacts)
        || command.with_homebrew
        || command.with_chocolatey
        || command.with_scoop
        || cfg.release.github.is_some()
        || cfg
            .prebuild
            .as_ref()
            .is_some_and(|prebuild| !prebuild.runs_on_crow());
    if platform == Platform::Github
        && provider == CiProvider::Actions
        && publishable_count > 0
        && (publishable_count == 1 || !binary_release)
        && command.packages.is_empty()
        && cfg.ci.packages.is_empty()
        && cfg.release.signing.required
        && (metadata.workspace_members.len() <= 1 || command.workspace || cfg.ci.workspace)
        && metadata
            .packages
            .iter()
            .all(|p| !p.is_publishable() || p.is_publishable_to_crates_io())
    {
        cli_overrides.default_publish_strategy = Some(crate::config::PublishStrategy::ReleasePlz);
    }
    let mut resolved =
        ResolvedCiInputs::resolve(workspace_root, &cfg, &cli_overrides, Some(&inference))?;
    if cfg.ci.independent_lanes && !resolved.step_runners.is_empty() {
        bail!("[ci].independent_lanes cannot be combined with step_runners");
    }
    if resolved.granular && platform == Platform::Forgejo {
        apply_granular_step_runners(&mut resolved.step_runners, resolved.runtime);
    }
    validate_runner(resolved.runner.as_deref())?;
    validate_runner(resolved.windows_runner.as_deref())?;
    let packages = cargo::select_packages(&metadata, &resolved.packages, resolved.workspace)?;
    let coordinated = resolved.publish_strategy == crate::config::PublishStrategy::Coordinated;
    let release_plz = resolved.publish_strategy == crate::config::PublishStrategy::ReleasePlz;
    if release_plz {
        crate::render::release_plz::validate_backend(provider, platform)?;
        if !resolved.packages.is_empty()
            || (metadata.workspace_members.len() > 1 && !resolved.workspace)
        {
            bail!(
                "release-plz publication requires the full workspace; use --workspace without --package selectors"
            );
        }
        if !resolved.publish_crates {
            bail!("release-plz requires --publish-crates");
        }
        if !ProjectConfig::can_persist_ci(workspace_root)?
            && cfg.ci.publish_strategy != crate::config::PublishStrategy::ReleasePlz
        {
            bail!(
                "persist publish_strategy = \"release-plz\" in the existing project config source before generating release-plz"
            );
        }
    }
    if coordinated {
        if platform != Platform::Github {
            bail!("coordinated workspace publication requires --platform github in v1");
        }
        if provider != CiProvider::Actions {
            bail!("coordinated workspace publication requires the Actions provider in v1");
        }
        if !resolved.workspace {
            bail!("coordinated workspace publication requires --workspace");
        }
        if !resolved.packages.is_empty() {
            bail!(
                "coordinated workspace publication cannot be combined with --package selectors; it releases the lockstep workspace"
            );
        }
    }
    if resolved.workspace_strategy == crate::cli::WorkspaceStrategy::Aggregate
        && ((resolved.publish_crates && !coordinated && !release_plz)
            || command.with_homebrew
            || command.with_chocolatey
            || command.with_scoop)
    {
        // Publication strategy is independent of ordinary member/aggregate CI.
        // A coordinated carrier supports either; separate package publishers
        // still cannot be combined with aggregate CI.
        bail!("aggregate workspace CI cannot be combined with crate or platform publishing");
    }
    if command.with_homebrew && resolved.runtime != Runtime::Nix {
        bail!("Homebrew tap publish requires --runtime nix");
    }
    // Chocolatey and Scoop are allowed with both runtimes: phase 3 will build
    // Windows artifacts on Windows runners, independent of the Linux CI runtime.
    let self_check = metadata
        .packages
        .iter()
        .any(|package| package.name == "simit");
    let windows_packagers = command.with_chocolatey || command.with_scoop;
    let with_artifacts = resolved.with_artifacts || command.with_homebrew || windows_packagers;
    let publish_crates =
        resolved.publish_crates || with_artifacts || command.with_homebrew || windows_packagers;
    if command.with_homebrew && !resolved.with_artifacts {
        eprintln!("--with-homebrew implies --with-artifacts; enabling it.");
    }
    if command.with_chocolatey && !resolved.with_artifacts {
        eprintln!("--with-chocolatey implies --with-artifacts; enabling it.");
    }
    if command.with_scoop && !resolved.with_artifacts {
        eprintln!("--with-scoop implies --with-artifacts; enabling it.");
    }
    let wants_codeberg_pages =
        command.with_codeberg_pages || cfg.ci.pages.is_some() || inferred_pages.is_some();
    if wants_codeberg_pages && resolved.runtime != Runtime::Nix {
        bail!("Codeberg Pages workflow generation requires --runtime nix");
    }
    let wants_vscode = command.with_vscode || cfg.vscode.is_some();
    if wants_vscode && resolved.runtime != Runtime::Nix {
        bail!("VS Code extension workflow generation requires --runtime nix");
    }
    let wants_jetbrains = command.with_jetbrains || cfg.jetbrains.is_some();
    if wants_jetbrains && resolved.runtime != Runtime::Nix {
        bail!("JetBrains plugin workflow generation requires --runtime nix");
    }
    let explicit_runners_cover_required =
        runner_overrides_cover_required_runners(&resolved, windows_packagers);
    if resolved.om_ci != OmCiMode::Off && resolved.runtime != Runtime::Nix {
        bail!("--with-om-ci requires --runtime nix");
    }
    if command.omnix_ref.is_some() && resolved.om_ci == OmCiMode::Off {
        eprintln!("--omnix-ref is ignored unless --with-om-ci or --om-ci-augment is enabled.");
    }
    let user_config = UserConfig::load().or_else(|err| {
        if platform == Platform::Github || explicit_runners_cover_required {
            Ok(UserConfig::default())
        } else {
            Err(err)
        }
    })?;
    let omnix_ref = command
        .omnix_ref
        .clone()
        .or_else(|| user_config.ci.tools.omnix.r#ref.clone())
        .unwrap_or_else(|| resolved.omnix_ref.clone());
    let mut options = resolved.ci_options(&cfg, with_artifacts, omnix_ref.clone());
    crate::ci_resolution::apply_cargo_metadata(&mut options, &metadata)?;
    options.partial_workspace_selection = packages.len() < metadata.workspace_members.len();
    options.publish_crates = publish_crates;
    let runner_override =
        if platform == Platform::Github && cfg.ci.platform != Some(Platform::Github) {
            command.runner.as_deref()
        } else {
            resolved.runner.as_deref()
        };
    let windows_runner_override =
        if platform == Platform::Github && cfg.ci.platform != Some(Platform::Github) {
            command.windows_runner.as_deref()
        } else {
            resolved.windows_runner.as_deref()
        };
    let runners = if resolved.runner_profile.is_some() {
        if let Some(label) = runner_override {
            ci::k8s_profile::hosted_ubuntu_fallback_for_label(label)?;
        }
        UserConfig::default().resolve_ci_runners(
            platform,
            resolved.runtime,
            runner_override,
            windows_runner_override,
            windows_packagers,
        )?
    } else {
        user_config.resolve_ci_runners(
            platform,
            resolved.runtime,
            runner_override,
            windows_runner_override,
            windows_packagers,
        )?
    };
    // belong to the Forgejo/Crow runner fleet.  Reusing them for a GitHub
    // workflow produces a syntactically valid file that cannot be scheduled
    // on a hosted GitHub runner.  GitHub uses the resolved hosted runner for
    // every ordinary step unless a future GitHub-specific runner map is added.
    let step_runners: BTreeMap<String, ResolvedRunner> = if platform == Platform::Github {
        BTreeMap::new()
    } else {
        resolved
            .step_runners
            .iter()
            .map(|(step, label)| {
                Ok((
                    step.clone(),
                    ResolvedRunner::literal(label).map_err(|e| {
                        anyhow::anyhow!("invalid step runner label for '{step}': {e}")
                    })?,
                ))
            })
            .collect::<Result<_>>()?
    };
    let persisted_runner =
        self_check_runner_override(runner_override, &runners.ci).map(str::to_owned);
    let persisted_windows_runner = runners.windows.as_ref().and_then(|runner| {
        self_check_runner_override(windows_runner_override, runner).map(str::to_owned)
    });
    let multi_package_workspace = metadata.workspace_members.len() > 1
        && resolved.workspace_strategy == crate::cli::WorkspaceStrategy::Members;
    let generation_packages =
        if resolved.workspace_strategy == crate::cli::WorkspaceStrategy::Aggregate {
            packages
                .iter()
                .find(|package| !options.exclude_packages.contains(&package.name))
                .into_iter()
                .collect::<Vec<_>>()
        } else {
            packages.iter().collect::<Vec<_>>()
        };
    let mut files = Vec::new();
    let k8s_consolidated = options
        .k8s_profile_context()
        .filter(|k8s| k8s.consolidation == crate::config::K8sConsolidation::Consolidated);
    if let Some(k8s) = k8s_consolidated {
        let self_check_runner = self_check_runner_override(resolved.runner.as_deref(), &runners.ci);
        let self_check_windows_runner = runners.windows.as_ref().and_then(|runner| {
            self_check_runner_override(resolved.windows_runner.as_deref(), runner)
        });
        let consolidated_options = CiOptions {
            repository_checks: true,
            publish_crates: publish_crates && !coordinated && !release_plz,
            package_scoped: false,
            workspace_strategy: resolved.workspace_strategy,
            ..options.clone()
        };
        let (ci_file, _plan) = ci::consolidation::render_consolidated_rust_workflow(
            &packages,
            SelfCheckOptions {
                enabled: self_check,
                release: cfg.release.github.is_some() || cfg.release.codeberg.is_some(),
                runner_override: self_check_runner,
                windows_runner_override: self_check_windows_runner,
                packages: &resolved.packages,
                workspace: resolved.workspace,
            },
            &runners,
            &consolidated_options,
            k8s,
        )?;
        files.push(ci_file);
        if !command.primary_only {
            for (index, package) in generation_packages.into_iter().enumerate() {
                let homebrew = if command.with_homebrew {
                    Some(homebrew_options(&cfg, &command.homebrew, package)?)
                } else {
                    None
                };
                let chocolatey = if command.with_chocolatey {
                    Some(chocolatey_options(&cfg, &command.chocolatey, package)?)
                } else {
                    None
                };
                let scoop = if command.with_scoop {
                    Some(scoop_options(&cfg, &command.scoop, package)?)
                } else {
                    None
                };
                let package_options = CiOptions {
                    repository_checks: index == 0,
                    homebrew,
                    chocolatey,
                    scoop,
                    publish_crates: publish_crates && !coordinated && !release_plz,
                    package_scoped: multi_package_workspace,
                    workspace_strategy: resolved.workspace_strategy,
                    ..options.clone()
                };
                files.extend(ci::non_qualification_files(ci::FilesRequest {
                    provider,
                    platform,
                    crow: &cfg.ci.crow,
                    runtime: resolved.runtime,
                    package,
                    file_suffix: multi_package_workspace.then_some(package.name.as_str()),
                    self_check: SelfCheckOptions {
                        enabled: false,
                        release: cfg.release.github.is_some() || cfg.release.codeberg.is_some(),
                        runner_override: self_check_runner,
                        windows_runner_override: self_check_windows_runner,
                        packages: &resolved.packages,
                        workspace: resolved.workspace,
                    },
                    runners: &runners,
                    options: package_options,
                    step_runners: &step_runners,
                })?);
            }
        }
    } else {
        for (index, package) in generation_packages.into_iter().enumerate() {
            let homebrew = if command.with_homebrew {
                Some(homebrew_options(&cfg, &command.homebrew, package)?)
            } else {
                None
            };
            let chocolatey = if command.with_chocolatey {
                Some(chocolatey_options(&cfg, &command.chocolatey, package)?)
            } else {
                None
            };
            let scoop = if command.with_scoop {
                Some(scoop_options(&cfg, &command.scoop, package)?)
            } else {
                None
            };
            let package_options = CiOptions {
                repository_checks: index == 0,
                homebrew,
                chocolatey,
                scoop,
                publish_crates: publish_crates && !coordinated && !release_plz,
                package_scoped: multi_package_workspace,
                workspace_strategy: resolved.workspace_strategy,
                ..options.clone()
            };
            let self_check_runner =
                self_check_runner_override(resolved.runner.as_deref(), &runners.ci);
            let self_check_windows_runner = runners.windows.as_ref().and_then(|runner| {
                self_check_runner_override(resolved.windows_runner.as_deref(), runner)
            });
            let render_files = if command.primary_only {
                ci::primary_files
            } else {
                ci::files
            };
            files.extend(render_files(ci::FilesRequest {
                provider,
                platform,
                crow: &cfg.ci.crow,
                runtime: resolved.runtime,
                package,
                file_suffix: multi_package_workspace.then_some(package.name.as_str()),
                self_check: SelfCheckOptions {
                    enabled: self_check && index == 0,
                    release: cfg.release.github.is_some() || cfg.release.codeberg.is_some(),
                    runner_override: self_check_runner,
                    windows_runner_override: self_check_windows_runner,
                    packages: &resolved.packages,
                    workspace: resolved.workspace,
                },
                runners: &runners,
                options: package_options,
                step_runners: &step_runners,
            })?);
        }
    }
    if release_plz && !command.primary_only {
        files.extend(crate::render::release_plz::files(
            &metadata,
            &cfg,
            resolved.runtime,
            &options,
        )?);
    } else if coordinated && !command.primary_only {
        if !publish_crates {
            bail!("coordinated workspace publication requires --publish-crates");
        }
        let plan = crate::commands::release_plan::build_release_plan(&metadata, &[])?;
        let ordered: Vec<(String, Vec<String>)> = plan
            .entries
            .iter()
            .map(|entry| (entry.package.name.clone(), entry.depends_on.clone()))
            .collect();
        let versions: Vec<(String, String)> = plan
            .entries
            .iter()
            .map(|entry| (entry.package.name.clone(), entry.package.version.clone()))
            .collect();
        if ordered.is_empty() {
            bail!("coordinated workspace publication requires at least one publishable package");
        }
        files.extend(ci::publish_workspace_files(
            platform,
            ci::PublishWorkspaceInputs {
                runtime: resolved.runtime,
                runner: &runners.release,
                options: options.clone(),
                plan: ordered,
                versions,
            },
        )?);
    } else if !command.primary_only
        && resolved.workspace_strategy == crate::cli::WorkspaceStrategy::Aggregate
        && publish_crates
    {
        for package in &packages {
            if package.is_publishable() {
                files.extend(ci::publish_files(
                    platform,
                    resolved.runtime,
                    package,
                    &runners.release,
                    options.clone(),
                )?);
            }
        }
    }
    if provider == CiProvider::Actions
        && cfg.ci_owns_nix_build_matrix(platform)
        && !options.nix_builds.is_empty()
    {
        files.push(ci::nix_build_matrix_file_with_k8s_profile(
            platform,
            &runners.ci,
            &options.nix_builds,
            &options.extra_setup,
            &options.ci_nix_substituters,
            &options.ci_nix_trusted_public_keys,
            &cfg.ci.nix_build,
            cfg.ci.nix_setup_action_ref.as_ref(),
            cfg.ci.k8s_profile_context(),
        )?);
    }
    if !command.primary_only
        && !cfg.ci.manual_gates.is_empty()
        && let Some(package) = packages.first()
    {
        files.push(ci::manual_gates_file(
            resolved.runtime,
            package,
            &runners,
            &options,
            &cfg.ci.manual_gates,
        ));
    }
    if !command.primary_only && !cfg.ci.target_smokes.is_empty() {
        files.push(ci::target_smokes_file_with_k8s_profile(
            &runners.ci,
            &options.push_branches,
            (
                &options.ci_nix_substituters,
                &options.ci_nix_trusted_public_keys,
            ),
            &cfg.ci.target_smokes,
            cfg.ci.nix_setup_action_ref.as_ref(),
            cfg.ci.k8s_profile_context(),
        )?);
    }
    if !command.primary_only && !cfg.ci.native_tests.is_empty() {
        files.push(ci::native_tests_file_with_k8s_profile(
            &options.push_branches,
            ci::rust_toolchain_channel(workspace_root).as_deref(),
            &cfg.ci.native_tests,
            cfg.ci.k8s_profile_context(),
        )?);
    }
    files.extend(prebuild_files(&cfg, cfg.ci.crow.format)?);
    if !command.primary_only
        && resolved.with_pypi_publish
        && cargo::has_pyo3_dep(&metadata.packages)
    {
        files.push(ci::maturin_publish_file(
            platform,
            resolved.runtime,
            &runners.ci,
            &options,
            &python::maturin_pyproject_dir(workspace_root)?,
        )?);
    }
    let pages = if command.primary_only {
        None
    } else {
        codeberg_pages_options(&cfg, &command, inferred_pages.as_ref())?
    };
    if let Some(pages) = &pages {
        let pages_runner = pages_runner_from_snapshots(
            command.runner.as_deref(),
            &workflow_snapshots,
            &runners.ci,
        )?;
        files.push(ci::pages_file_with_nix_setup(
            platform,
            &pages_runner,
            pages,
            cfg.ci.nix_setup_action_ref.as_ref(),
        )?);
    }
    if !command.primary_only && wants_vscode {
        let vscode = vscode_options(&cfg)?;
        let vscode_runner = vscode_runner(platform, &vscode, &runners.release)?;
        files.push(ci::vscode_extension_file_with_nix_setup(
            platform,
            resolved.runtime,
            &vscode_runner,
            &vscode,
            cfg.release.tag_prefix,
            cfg.ci.nix_setup_action_ref.as_ref(),
        )?);
    }
    if !command.primary_only && wants_jetbrains {
        let jetbrains = jetbrains_options(&cfg)?;
        let jetbrains_runner = jetbrains_runner(platform, &jetbrains, &runners.release)?;
        files.push(ci::jetbrains_plugin_file_with_nix_setup(
            platform,
            resolved.runtime,
            &jetbrains_runner,
            &jetbrains,
            cfg.release.tag_prefix,
            cfg.ci.nix_setup_action_ref.as_ref(),
        )?);
    }
    let persisted_ci = resolved.persisted_ci(
        &cfg,
        platform,
        with_artifacts,
        &omnix_ref,
        persisted_runner.clone(),
        persisted_windows_runner,
    );
    let mut persisted_ci = persisted_ci;
    if command.reset_step_runners {
        persisted_ci.nix_system_runners.clear();
        persisted_ci.runner = persisted_runner;
    }
    persisted_ci.provider = Some(provider);
    persisted_ci.publish_crates = publish_crates;
    if command.with_codeberg_pages {
        persisted_ci.pages = Some(codeberg_pages_config(pages.as_ref())?);
    } else if let Some(pages) = cfg.ci.pages.clone().or(inferred_pages) {
        // Explicit project config owns Pages overrides. Workflow inference is
        // only a fallback for repositories that have not persisted them yet.
        persisted_ci.pages = Some(pages);
    }
    let persisted_in_simit_toml =
        workspace_root.join("simit.toml").exists() && cfg.ci == persisted_ci;
    let mut regeneration_inputs = resolved.clone();
    regeneration_inputs.runner.clone_from(&persisted_ci.runner);
    regeneration_inputs
        .windows_runner
        .clone_from(&persisted_ci.windows_runner);
    let check_message = format!(
        "CI workflows are not up to date; run `{}`",
        render_regeneration_command(
            &command,
            backend,
            &regeneration_inputs,
            with_artifacts,
            publish_crates,
            &omnix_ref,
            persisted_in_simit_toml
        )
    );
    let trust_overrides = TrustOverrides {
        key: command.maintainer_key.clone(),
        trust_root: command.maintainers_gpg.clone(),
    };
    maybe_push_deny_template(
        workspace_root,
        resolved.with_deny && !command.primary_only,
        command.check,
        &mut files,
    );
    if (publish_crates || with_artifacts) && !command.primary_only {
        if command.plan_json {
            release_trust::require_committed(workspace_root, &cfg, &trust_overrides)?;
        } else {
            files.push(release_trust::generated_file(
                workspace_root,
                &cfg,
                &trust_overrides,
                command.check,
            )?);
        }
    }

    if command.check {
        reconcile_ci_files(workspace_root, files, &check_message, &command, None)?;
        if command.primary_only {
            Ok(())
        } else {
            upgrade::update_readme_badges_if_present(workspace_root, true, command.diff)
        }
    } else {
        reconcile_ci_files(
            workspace_root,
            files,
            &check_message,
            &command,
            Some(&persisted_ci),
        )?;
        if command.primary_only || command.plan_json {
            return Ok(());
        }
        if ProjectConfig::can_persist_ci(workspace_root)? {
            ProjectConfig::write_ci(workspace_root, &persisted_ci)?;
        }
        upgrade::update_readme_badges_if_present(workspace_root, false, false)?;
        registry::touch_current_project_or_warn([("ci", FeatureStatus::Managed)]);
        Ok(())
    }
}

fn run_prebuild_only(command: &InitCiCommand) -> Result<()> {
    let workspace_root = workflow_workspace_root()?;
    if !workspace_root.join("flake.nix").is_file() {
        bail!("Prebuild workflow generation requires flake.nix at the workspace root");
    }
    let cfg = ProjectConfig::load(&workspace_root)?;
    let crow_prebuild = cfg
        .prebuild
        .as_ref()
        .is_some_and(crate::config::PrebuildConfig::runs_on_crow);
    validate_prebuild_only_options(command, crow_prebuild)?;
    let files = prebuild_files(&cfg, command.crow_format.unwrap_or(cfg.ci.crow.format))?;
    if files.is_empty() {
        bail!("--prebuild-only requires a [prebuild] configuration");
    }
    let message = "Prebuild workflow is not up to date; run `simit init ci --prebuild-only`";
    let mut expected = files
        .iter()
        .map(|file| file.relative_path.clone())
        .collect::<BTreeSet<_>>();
    // A flake-backed config cannot persist the `--platform` that generated its matrix, and
    // [ci.nix_build] renders only on GitHub Actions.
    let primary_platform = command.platform.or(cfg.ci.platform).unwrap_or(
        if cfg.ci.nix_build == NixBuildConfig::default() {
            Platform::Forgejo
        } else {
            Platform::Github
        },
    );
    if cfg.ci.provider.unwrap_or(CiProvider::Actions) == CiProvider::Actions
        && cfg.ci_owns_nix_build_matrix(primary_platform)
        && !cfg.ci.nix_builds.is_empty()
    {
        // The primary scope owns the qualification matrix; this scope must not remove it.
        expected.insert(PathBuf::from(Platform::Github.workflow_dir()).join("nix-builds.yaml"));
    }
    if command.check {
        project::check_generated_files(&workspace_root, &files, message, command.diff)?;
        let obsolete = obsolete_nix_workflows(&workspace_root, Platform::Github, &expected);
        if !obsolete.is_empty() {
            bail!(
                "{message}:\n{}",
                obsolete
                    .into_iter()
                    .map(|path| format!("{} is superseded", path.display()))
                    .collect::<Vec<_>>()
                    .join("\n")
            );
        }
    } else {
        project::write_generated_files(&workspace_root, &files)?;
        for relative in obsolete_nix_workflows(&workspace_root, Platform::Github, &expected) {
            fs::remove_file(workspace_root.join(&relative))
                .with_context(|| format!("removing obsolete {}", relative.display()))?;
        }
        registry::touch_current_project_or_warn([("ci", FeatureStatus::Managed)]);
    }
    Ok(())
}

fn validate_prebuild_only_options(command: &InitCiCommand, crow_prebuild: bool) -> Result<()> {
    if command
        .platform
        .is_some_and(|platform| platform != Platform::Github)
    {
        bail!("--prebuild-only only supports --platform github");
    }
    // `[prebuild].provider` decides what renders; Crow options may only confirm a Crow prebuild.
    if !crow_prebuild
        && (command.ci_provider == Some(CiProvider::Crow) || command.crow_format.is_some())
    {
        bail!(
            "--prebuild-only --ci-provider crow and --crow-format require [prebuild] provider = \"crow\""
        );
    }
    if command
        .runtime
        .is_some_and(|runtime| runtime != RuntimeChoice::Nix)
    {
        bail!("--prebuild-only only supports --runtime nix");
    }
    let homebrew_overrides = command.homebrew.name.is_some()
        || command.homebrew.tap.is_some()
        || !command.homebrew.binary.is_empty()
        || command.homebrew.description.is_some()
        || command.homebrew.homepage.is_some()
        || command.homebrew.license.is_some()
        || command.homebrew.download_repo.is_some()
        || command.homebrew.archive_pattern.is_some()
        || !command.homebrew.no_platform.is_empty();
    let chocolatey_overrides = command.chocolatey.name.is_some()
        || command.chocolatey.id.is_some()
        || command.chocolatey.title.is_some()
        || command.chocolatey.authors.is_some()
        || command.chocolatey.description.is_some()
        || command.chocolatey.summary.is_some()
        || command.chocolatey.project_url.is_some()
        || command.chocolatey.license_url.is_some()
        || command.chocolatey.icon_url.is_some()
        || command.chocolatey.package_source_url.is_some()
        || command.chocolatey.docs_url.is_some()
        || command.chocolatey.bug_tracker_url.is_some()
        || command.chocolatey.project_source_url.is_some()
        || command.chocolatey.tags.is_some()
        || command.chocolatey.release_notes_url.is_some()
        || command.chocolatey.download_repo.is_some()
        || command.chocolatey.archive_pattern.is_some()
        || command.chocolatey.push_source.is_some();
    let scoop_overrides = command.scoop.name.is_some()
        || command.scoop.bucket.is_some()
        || command.scoop.description.is_some()
        || command.scoop.homepage.is_some()
        || command.scoop.license.is_some()
        || command.scoop.download_repo.is_some()
        || command.scoop.archive_pattern.is_some()
        || !command.scoop.binary.is_empty()
        || !command.scoop.no_arch.is_empty();
    if command.pages_only
        || !command.packages.is_empty()
        || command.workspace
        || command.workspace_strategy.is_some()
        || command.coordinated_publish.is_some()
        || command.publish_strategy.is_some()
        || command.runner.is_some()
        || command.windows_runner.is_some()
        || !command.step_runner.is_empty()
        || command.reset_step_runners
        || command.granular
        || command.maintainer_key.is_some()
        || command.maintainers_gpg.is_some()
        || command.release_smoke_command.is_some()
        || command.with_nextest.is_some()
        || command.with_msrv.is_some()
        || command.with_audit.is_some()
        || command.with_deny.is_some()
        || command.with_docs.is_some()
        || command.with_om_ci.is_some()
        || command.om_ci_augment.is_some()
        || command.omnix_ref.is_some()
        || command.with_artifacts.is_some()
        || command.with_pypi_publish.is_some()
        || command.publish_crates.is_some()
        || command.with_homebrew
        || command.with_chocolatey
        || command.with_scoop
        || command.with_codeberg_pages
        || command.with_vscode
        || command.with_jetbrains
        || command.pages_repo.is_some()
        || command.pages_canonical_domain.is_some()
        || command.pages_site_output.is_some()
        || command.pages_token_secret.is_some()
        || command.pages_source_branch.is_some()
        || command.pages_deploy_app.is_some()
        || homebrew_overrides
        || chocolatey_overrides
        || scoop_overrides
    {
        bail!("unrelated CI and release options are not supported with --prebuild-only");
    }
    Ok(())
}

fn workflow_workspace_root() -> Result<PathBuf> {
    let current_dir = std::env::current_dir().context("reading current directory")?;
    if cargo::find_manifest(&current_dir).is_ok() {
        return Ok(cargo::metadata_for_current_dir()?
            .workspace_root
            .into_std_path_buf());
    }
    Ok(python::find_project_root(&current_dir).unwrap_or(current_dir))
}

fn run_pages_only(command: &InitCiCommand) -> Result<()> {
    let workspace_root = workflow_workspace_root()?;
    let cfg = ProjectConfig::load(&workspace_root)?;
    let qualified = cfg.ci.qualified_by.is_some();
    let platform = command
        .platform
        .or(cfg.ci.platform)
        .unwrap_or(if qualified {
            Platform::Github
        } else {
            Platform::Forgejo
        });
    if qualified && platform != Platform::Github {
        bail!("[ci].qualified_by requires --platform github");
    }
    if platform == Platform::Gitlab {
        bail!("Pages-only generation supports GitHub or Forgejo Actions");
    }
    if command
        .ci_provider
        .is_some_and(|provider| provider != CiProvider::Actions)
    {
        bail!("Pages-only generation requires the Actions provider");
    }
    crate::render::workflow_templates::validate_backend(&cfg.ci, CiProvider::Actions, platform)?;
    let snapshots = workflow_snapshots_for_platform(&workspace_root, platform)?;
    let inference = CiInference::from_workflows(&snapshots)?;
    let pages_workflow = snapshots
        .iter()
        .find(|snapshot| workflow_name(&snapshot.relative_path) == Some("pages"));
    let inferred_pages = infer_pages_from_workflows(
        &workspace_root,
        platform,
        &cfg,
        &snapshots,
        command.pages_repo.as_deref(),
    )?;
    let inferred_runner = pages_workflow
        .and_then(literal_runner_from_workflow)
        .or_else(|| inference.runner.map(|label| vec![label]))
        .or_else(|| snapshots.iter().find_map(literal_runner_from_workflow));

    let runner = match platform {
        Platform::Github => match command.runner.as_deref() {
            Some(label) => ResolvedRunner::literal(label)?,
            None => match inferred_runner {
                Some(labels) => ResolvedRunner::from_labels(labels)?,
                None => ResolvedRunner::literal("ubuntu-latest")?,
            },
        },
        Platform::Forgejo => match command.runner.as_deref() {
            Some(label) => ResolvedRunner::literal(label)?,
            None => match pages_workflow
                .and_then(literal_runner_from_workflow)
                .or_else(|| cfg.ci.runner.as_deref().map(|label| vec![label.to_owned()]))
                .or(inferred_runner)
            {
                Some(labels) => ResolvedRunner::from_labels(labels)?,
                None => bail!("Forgejo Pages generation requires --runner or [ci].runner"),
            },
        },
        Platform::Gitlab => unreachable!(),
    };
    let pages = codeberg_pages_options(&cfg, command, inferred_pages.as_ref())?;
    if pages.is_none() && !qualified {
        bail!(
            "--pages-only requires --with-pages, [ci.pages], or an existing managed Pages workflow"
        );
    }
    if (pages.is_some() || !qualified) && !workspace_root.join("flake.nix").is_file() {
        bail!("Pages workflow generation requires flake.nix at the workspace root");
    }
    let files = pages
        .iter()
        .map(|pages| {
            ci::pages_file_with_nix_setup(
                platform,
                &runner,
                pages,
                cfg.ci.nix_setup_action_ref.as_ref(),
            )
        })
        .collect::<Result<Vec<_>>>()?;
    // A qualified repository owns no qualification workflows: simit-generated
    // ones (marker-checked, so handwritten files are never touched) are drift.
    let obsolete = if qualified {
        project::obsolete_generated_workflows(&workspace_root, &files, is_primary_ci_workflow_name)?
    } else {
        Vec::new()
    };
    let message = if qualified {
        "Qualification is delegated by [ci].qualified_by; run `simit init ci`".to_owned()
    } else {
        format!(
            "Pages workflow is not up to date; run `simit init ci --pages-only --platform {}`",
            platform.as_str()
        )
    };

    if command.check {
        project::reconcile_generated_files(
            &workspace_root,
            &files,
            &obsolete,
            &message,
            true,
            command.diff,
        )?;
        if qualified {
            upgrade::update_readme_badges_if_present(&workspace_root, true, command.diff)?;
        }
    } else {
        project::reconcile_generated_files(
            &workspace_root,
            &files,
            &obsolete,
            &message,
            false,
            false,
        )?;
        if command.with_codeberg_pages && ProjectConfig::can_persist_ci(&workspace_root)? {
            let mut persisted_ci = cfg.ci;
            persisted_ci.pages = Some(codeberg_pages_config(pages.as_ref())?);
            ProjectConfig::write_ci(&workspace_root, &persisted_ci)?;
        }
        registry::touch_current_project_or_warn([("ci", FeatureStatus::Managed)]);
        if qualified {
            upgrade::update_readme_badges_if_present(&workspace_root, false, false)?;
        }
    }
    Ok(())
}

fn run_nix_only(command: &InitCiCommand) -> Result<()> {
    let workspace_root = std::env::current_dir().context("reading current directory")?;
    run_nix_only_at(command, &workspace_root)
}

/// Publication shapes the Nix-only publishers cannot honour. Generation and
/// the drift audit both call this before any platform-specific early return.
pub(crate) fn validate_nix_only_publication(
    cfg: &ProjectConfig,
    platform: Platform,
    trust_root_override: Option<&str>,
) -> Result<()> {
    if !cfg.ci.publish_crates {
        return Ok(());
    }
    if platform == Platform::Gitlab {
        bail!("Nix-only crate publication requires GitHub or Forgejo Actions");
    }
    match cfg.ci.publish_strategy {
        crate::config::PublishStrategy::Members => {}
        crate::config::PublishStrategy::Coordinated if platform == Platform::Github => {}
        crate::config::PublishStrategy::Coordinated => {
            bail!("Nix-only coordinated crate publication requires GitHub Actions")
        }
        strategy @ crate::config::PublishStrategy::ReleasePlz => bail!(
            "Nix-only crate publication supports publish_strategy = \"members\" or \"coordinated\"; got {strategy:?}"
        ),
    }
    if cfg.ci.om_ci || cfg.ci.om_ci_augment {
        bail!("Nix-only crate publication does not support om_ci; use language CI for Omnix");
    }
    // Signed-tag workflows import the fixed keys/maintainers.gpg path.
    let trust_root = trust_root_override.unwrap_or(&cfg.release.signing.trust_root);
    if Path::new(trust_root) != Path::new("keys/maintainers.gpg") {
        bail!(
            "Nix-only crate publication requires the default keys/maintainers.gpg trust root; got {trust_root}"
        );
    }
    Ok(())
}

/// crates.io publish workflows for a Nix-only Cargo workspace.
///
/// Each publishable member gets the same tag-triggered source workflow and
/// paired trusted publisher as aggregate language CI. The tag workflow runs a
/// flake check only when the primary Nix-only CI does.
pub(crate) fn nix_only_publish_files(
    workspace_root: &Path,
    cfg: &ProjectConfig,
    platform: Platform,
    runner: &ResolvedRunner,
) -> Result<Vec<project::GeneratedFile>> {
    if !cfg.ci.publish_crates {
        return Ok(Vec::new());
    }
    validate_nix_only_publication(cfg, platform, None)?;
    if !workspace_root.join("Cargo.toml").is_file() {
        bail!("[ci].publish_crates requires a Cargo workspace at the project root");
    }
    let metadata = cargo::cargo_metadata(&cargo::find_manifest(workspace_root)?)?;
    let options = CiOptions {
        tag_prefix: cfg.release.tag_prefix,
        nix_setup_action_ref: cfg.ci.nix_setup_action_ref.clone(),
        nix_substituters: cfg.release.artifacts.substituters.clone(),
        nix_trusted_public_keys: cfg.release.artifacts.trusted_public_keys.clone(),
        ci_nix_substituters: cfg.ci_cache_artifacts().substituters,
        ci_nix_trusted_public_keys: cfg.ci_cache_artifacts().trusted_public_keys,
        nix_flake_check: !cfg.ci.nix_build.only,
        all_features: cfg.ci.all_features.unwrap_or(true),
        unit_tests_only: cfg.ci.unit_tests_only,
        publish_crates: true,
        extra_setup: cfg.ci.extra_setup.clone(),
        extra_env: cfg
            .ci
            .extra_env
            .iter()
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect(),
        required_secrets: cfg.ci.required_secrets.clone(),
        required_env: cfg.ci.required_env.clone(),
        push_branches: cfg.ci.push_branches.clone(),
        required_gates: cfg.ci.required_gates.clone(),
        ..CiOptions::default()
    };
    let members = cargo::select_packages(&metadata, &[], true)?;
    let crates_io = |name: &str| {
        members
            .iter()
            .find(|member| member.name == name)
            .map(cargo::Package::is_publishable_to_crates_io)
    };
    let coordinated = cfg.ci.publish_strategy == crate::config::PublishStrategy::Coordinated;
    // The coordinated plan publishes every publishable member to crates.io.
    if let Some(member) = members.iter().find(|member| {
        coordinated && member.is_publishable() && !member.is_publishable_to_crates_io()
    }) {
        bail!(
            "coordinated Nix-only publication targets crates.io; {} publishes to another registry",
            member.name
        );
    }
    let mut files = Vec::new();
    for package in &members {
        // The generated publisher targets crates.io with CRATES_IO_API_TOKEN,
        // so every local registry dependency must also reach crates.io.
        if package.is_publishable_to_crates_io() {
            for dependency in &package.dependencies {
                if !(dependency.path.is_some() && dependency.is_publish_ordering()) {
                    continue;
                }
                match crates_io(&dependency.name) {
                    Some(false) => bail!(
                        "{} depends on workspace member {} which is not published to crates.io",
                        package.name,
                        dependency.name
                    ),
                    // Members publishers share one tag and run concurrently.
                    Some(true) if !coordinated => bail!(
                        "{} depends on workspace member {}; set publish_strategy = \"coordinated\" for dependency-ordered publication",
                        package.name,
                        dependency.name
                    ),
                    _ => {}
                }
            }
            if coordinated {
                continue;
            }
            files.extend(ci::publish_files(
                platform,
                Runtime::Nix,
                package,
                runner,
                options.clone(),
            )?);
        }
    }
    if coordinated {
        let plan = crate::commands::release_plan::build_release_plan(&metadata, &[])?;
        files.extend(ci::publish_workspace_files(
            platform,
            ci::PublishWorkspaceInputs {
                runtime: Runtime::Nix,
                runner,
                options,
                plan: plan
                    .entries
                    .iter()
                    .map(|entry| (entry.package.name.clone(), entry.depends_on.clone()))
                    .collect(),
                versions: plan
                    .entries
                    .iter()
                    .map(|entry| (entry.package.name.clone(), entry.package.version.clone()))
                    .collect(),
            },
        )?);
    }
    if files.is_empty() {
        bail!("[ci].publish_crates requires at least one publishable workspace package");
    }
    Ok(files)
}

fn run_nix_only_at(command: &InitCiCommand, workspace_root: &Path) -> Result<()> {
    if !workspace_root.join("flake.nix").is_file() {
        bail!("Nix CI generation requires flake.nix at the workspace root");
    }
    let mut cfg = ProjectConfig::load(workspace_root)?;
    if cfg.ci.nix_build.only && command.runtime == Some(RuntimeChoice::Cargo) {
        bail!("[ci.nix_build].only requires --runtime nix");
    }
    let platform = command
        .platform
        .or(cfg.ci.platform)
        .unwrap_or(Platform::Forgejo);
    let provider = command
        .ci_provider
        .or(cfg.ci.provider)
        .unwrap_or(CiProvider::Actions);
    let _backend = CiBackend::from_parts(provider, platform)?;
    cfg.ci.validate_effective_backend(provider, platform)?;
    ci::custody::validate_backend(&cfg.ci, provider, platform)?;
    crate::render::workflow_templates::validate_backend(&cfg.ci, provider, platform)?;
    validate_review_policy_backend(&cfg, platform, provider)?;
    let configured_publish_crates = cfg.ci.publish_crates;
    // Resolve CLI overrides before validation and persistence. These options
    // belong to language/release workflows; Nix-only renderers cannot honour
    // them, and accepting them would silently remove the requested gate.
    for (cli, configured) in [
        (command.with_nextest, &mut cfg.ci.with_nextest),
        (
            command.with_nix_cargo_cache,
            &mut cfg.ci.with_nix_cargo_cache,
        ),
        (command.with_msrv, &mut cfg.ci.with_msrv),
        (command.with_audit, &mut cfg.ci.with_audit),
        (command.with_deny, &mut cfg.ci.with_deny),
        (command.with_docs, &mut cfg.ci.with_docs),
        (command.with_artifacts, &mut cfg.ci.with_artifacts),
        (command.with_pypi_publish, &mut cfg.ci.with_pypi_publish),
        (command.publish_crates, &mut cfg.ci.publish_crates),
    ] {
        *configured = cli.unwrap_or(*configured);
    }
    cfg.ci.nix_flake_check = command.nix_flake_check.or(cfg.ci.nix_flake_check);
    // Moving to another runner fleet also drops the old fleet's per-system labels.
    if command.reset_step_runners {
        cfg.ci.nix_system_runners.clear();
    }
    cfg.ci.validate_nix_only_language_options()?;
    if cfg.ci.publish_crates
        && !configured_publish_crates
        && !ProjectConfig::can_persist_ci(workspace_root)?
    {
        bail!(
            "persist [ci].publish_crates = true in the existing project config source before generating Nix-only crate publishers"
        );
    }
    if command.with_homebrew
        || command.with_chocolatey
        || command.with_scoop
        || command.with_vscode
        || command.with_jetbrains
        || command.coordinated_publish.is_some()
        || command.publish_strategy.is_some()
        || !cfg.ci.required_gates.is_empty()
        || !cfg.ci.manual_gates.is_empty()
    {
        bail!("release and language-specific options are not supported for Nix-only CI");
    }

    let system_runners = cfg.ci.nix_system_runners.clone();
    if !system_runners.is_empty() {
        if platform != Platform::Github {
            bail!("[ci].nix_system_runners requires `--platform github`");
        }
        if command.runner.is_some() {
            bail!(
                "--runner cannot be combined with [ci].nix_system_runners; edit the per-system runner map instead"
            );
        }
    }

    let workflow_snapshots = if provider == CiProvider::Actions && platform != Platform::Gitlab {
        workflow_snapshots_for_platform(workspace_root, platform)?
    } else {
        Vec::new()
    };
    let inferred_primary_runner = if cfg.ci.runner_profile.is_some() {
        None
    } else {
        workflow_snapshots
            .iter()
            .filter(|snapshot| workflow_name(&snapshot.relative_path) != Some("pages"))
            .find_map(literal_runner_from_workflow)
            .filter(|labels| labels.len() == 1)
            .and_then(|mut labels| labels.pop())
    };
    let runner = match platform {
        Platform::Github if !system_runners.is_empty() => {
            if cfg.ci.runner_profile.is_some() {
                system_runners.get("x86_64-linux").map_or(
                    ci::k8s_profile::DEFAULT_HOSTED_UBUNTU_FALLBACK,
                    String::as_str,
                )
            } else {
                system_runners
                    .values()
                    .next()
                    .map(String::as_str)
                    .expect("validated non-empty native runner map")
            }
        }
        Platform::Github => command
            .runner
            .as_deref()
            .or(cfg.ci.runner.as_deref())
            .or(inferred_primary_runner.as_deref())
            .unwrap_or("ubuntu-latest"),
        Platform::Forgejo => command
            .runner
            .as_deref()
            .or(cfg.ci.runner.as_deref())
            .or(inferred_primary_runner.as_deref())
            .context("Nix-only Forgejo CI requires --runner")?,
        Platform::Gitlab => command
            .runner
            .as_deref()
            .or(cfg.ci.runner.as_deref())
            .unwrap_or("shared"),
    };
    let runner = runner.to_owned();
    let inferred_pages = if command.primary_only
        || provider != CiProvider::Actions
        || platform == Platform::Gitlab
    {
        None
    } else {
        infer_pages_from_workflows(
            workspace_root,
            platform,
            &cfg,
            &workflow_snapshots,
            command.pages_repo.as_deref(),
        )?
    };
    let pages = if command.primary_only {
        None
    } else {
        codeberg_pages_options(&cfg, command, inferred_pages.as_ref())?
    };
    let mut crow = cfg.ci.crow.clone();
    if let Some(format) = command.crow_format {
        crow.format = format;
    }
    let files = if provider == CiProvider::Crow {
        if pages.is_some() {
            bail!("Codeberg Pages is not supported for Crow Nix-only CI");
        }
        crow_nix_only_files(&cfg, &crow, &ResolvedRunner::literal(&runner)?)?
    } else {
        let generated = if platform == Platform::Gitlab {
            project::GeneratedFile {
                relative_path: PathBuf::from(".gitlab-ci.yml"),
                content: ci::gitlab_nix_flake_workflow(),
            }
        } else {
            if cfg.ci.runner_profile.is_some() && system_runners.is_empty() {
                ci::k8s_profile::hosted_ubuntu_fallback_for_label(&runner)?;
            }
            ci::nix_flake_ci_file_with_k8s_profile(
                platform,
                &ResolvedRunner::literal(&runner)?,
                &system_runners,
                &cfg.ci_cache_artifacts(),
                &cfg.ci.components,
                &cfg.ci.push_branches,
                cfg.ci.nix_setup_action_ref.as_ref(),
                cfg.ci.k8s_profile_context(),
                ci::k8s_profile::config_requires_primary_kvm(&cfg.ci),
            )?
        };
        let mut files = if cfg.ci.nix_build.only {
            Vec::new()
        } else {
            vec![generated]
        };
        if provider == CiProvider::Actions
            && cfg.ci_owns_nix_build_matrix(platform)
            && !cfg.ci.nix_builds.is_empty()
        {
            files.push(ci::nix_build_matrix_file_with_k8s_profile(
                platform,
                &ResolvedRunner::literal(&runner)?,
                &cfg.ci.nix_builds,
                &cfg.ci.extra_setup,
                &cfg.ci_cache_artifacts().substituters,
                &cfg.ci_cache_artifacts().trusted_public_keys,
                &cfg.ci.nix_build,
                cfg.ci.nix_setup_action_ref.as_ref(),
                cfg.ci.k8s_profile_context(),
            )?);
        }
        if !command.primary_only && cfg.ci.publish_crates {
            validate_nix_only_publication(
                &cfg,
                platform,
                command.maintainers_gpg.as_ref().map(|path| path.as_str()),
            )?;
            files.extend(nix_only_publish_files(
                workspace_root,
                &cfg,
                platform,
                &ResolvedRunner::literal(&runner)?,
            )?);
            let overrides = TrustOverrides {
                key: command.maintainer_key.clone(),
                trust_root: command.maintainers_gpg.clone(),
            };
            if command.plan_json {
                release_trust::require_committed(workspace_root, &cfg, &overrides)?;
            } else {
                files.push(release_trust::generated_file(
                    workspace_root,
                    &cfg,
                    &overrides,
                    command.check,
                )?);
            }
        }
        if !command.primary_only && !cfg.ci.target_smokes.is_empty() {
            let cache = cfg.ci_cache_artifacts();
            files.push(ci::target_smokes_file_with_k8s_profile(
                &ResolvedRunner::literal(&runner)?,
                &cfg.ci.push_branches,
                (&cache.substituters, &cache.trusted_public_keys),
                &cfg.ci.target_smokes,
                cfg.ci.nix_setup_action_ref.as_ref(),
                cfg.ci.k8s_profile_context(),
            )?);
        }
        if !command.primary_only && !cfg.ci.native_tests.is_empty() {
            files.push(ci::native_tests_file_with_k8s_profile(
                &cfg.ci.push_branches,
                ci::rust_toolchain_channel(workspace_root).as_deref(),
                &cfg.ci.native_tests,
                cfg.ci.k8s_profile_context(),
            )?);
        }
        files.extend(prebuild_files(&cfg, cfg.ci.crow.format)?);
        if let Some(pages) = &pages {
            let fallback_runner = ResolvedRunner::literal(&runner)?;
            let pages_runner = pages_runner_from_snapshots(
                command.runner.as_deref(),
                &workflow_snapshots,
                &fallback_runner,
            )?;
            files.push(ci::pages_file_with_nix_setup(
                platform,
                &pages_runner,
                pages,
                cfg.ci.nix_setup_action_ref.as_ref(),
            )?);
        }
        files
    };
    let mut remediation = regeneration_base(command, CiBackend::from_parts(provider, platform)?);
    remediation.push_str(" --runtime nix");
    if system_runners.is_empty()
        && (command.runner.is_some()
            || (platform == Platform::Forgejo
                && cfg.ci.runner.is_none()
                && inferred_primary_runner.is_none()))
    {
        write!(remediation, " --runner {}", shell_word(&runner)).expect("write");
    }
    let message = if system_runners.is_empty() {
        format!("Nix-only CI is not up to date; run `{remediation}`")
    } else {
        format!(
            "Nix-only CI is not up to date; run `{remediation}` (edit [ci.nix_system_runners] for native labels)"
        )
    };
    // --check reconciles exactly like a write, so it also reports the stale generated
    // workflows a write would remove (e.g. a GitHub matrix after moving to GitLab).
    let persisted_ci = if command.check || command.primary_only {
        None
    } else {
        let mut persisted_ci = cfg.ci;
        persisted_ci.provider = Some(provider);
        persisted_ci.platform = Some(platform);
        persisted_ci.runtime = Some(Runtime::Nix);
        persisted_ci.crow = crow;
        persisted_ci.runner = system_runners.is_empty().then(|| runner.clone());
        if command.reset_step_runners {
            persisted_ci.step_runners.clear();
        }
        if command.with_codeberg_pages {
            persisted_ci.pages = Some(codeberg_pages_config(pages.as_ref())?);
        } else if let Some(pages) = persisted_ci.pages.clone().or(inferred_pages) {
            persisted_ci.pages = Some(pages);
        }
        Some(persisted_ci)
    };
    reconcile_ci_files(
        workspace_root,
        files,
        &message,
        command,
        persisted_ci.as_ref(),
    )?;
    if let Some(persisted_ci) = persisted_ci.filter(|_| !command.plan_json) {
        if ProjectConfig::can_persist_ci(workspace_root)? {
            ProjectConfig::write_ci(workspace_root, &persisted_ci)?;
        }
        registry::touch_current_project_or_warn([("ci", FeatureStatus::Managed)]);
    }
    Ok(())
}

/// Crow workflows for a Nix-only flake project, shared by `init ci` and the
/// CI audit so both expect the same files.
pub(crate) fn crow_nix_only_files(
    cfg: &ProjectConfig,
    crow: &crate::config::CrowCiConfig,
    runner: &ResolvedRunner,
) -> Result<Vec<project::GeneratedFile>> {
    if cfg.ci.publish_crates
        || !cfg.ci.target_smokes.is_empty()
        || !cfg.ci.native_tests.is_empty()
        || !cfg.ci.extra_setup.is_empty()
        || !cfg.ci_cache_artifacts().substituters.is_empty()
    {
        // Config loading already rejects every [ci.nix_build] option outside Actions.
        bail!(
            "Crow Nix-only CI supports [ci].nix_builds, components, runner and [ci.crow]; publish_crates, target_smokes, native_tests, extra_setup and cache substituters require the Actions provider"
        );
    }
    if crow.check_command.is_some()
        || crow.check_secret.is_some()
        || crow.check_push_secret.is_some()
    {
        bail!(
            "[ci.crow].check_command/check_secret/check_push_secret are not supported on the Crow Nix-only CI path"
        );
    }
    let mut files = vec![crate::render::crow::nix_flake_ci_file(
        crow.format,
        crow,
        runner,
        &cfg.ci.nix_builds,
        &cfg.ci.components,
    )?];
    files.extend(prebuild_files(cfg, crow.format)?);
    Ok(files)
}

/// The `[prebuild]` workflows: GitHub Actions by default, `.crow/prebuild.*` in the
/// effective Crow format for `provider = "crow"`, plus the
/// `.crow/prebuild-qualify-*` workflows when `[prebuild].qualify` is set.
pub(crate) fn prebuild_files(
    cfg: &ProjectConfig,
    crow_format: CrowWorkflowFormat,
) -> Result<Vec<project::GeneratedFile>> {
    let Some(prebuild) = &cfg.prebuild else {
        return Ok(Vec::new());
    };
    if prebuild.runs_on_crow() {
        let mut files = vec![crate::render::crow::prebuild_file(
            crow_format,
            &cfg.ci.crow,
            prebuild.effective_nix_builds(&cfg.ci),
            prebuild,
            cfg.release.attic.as_ref(),
        )?];
        if !prebuild.qualify.is_empty() {
            files.extend(crate::render::crow::qualify_files(
                crow_format,
                &cfg.ci.crow,
                prebuild,
            )?);
        }
        return Ok(files);
    }
    Ok(vec![ci::github_prebuild_file_with_nix_setup(
        prebuild.effective_system_runners(&cfg.ci),
        prebuild.effective_nix_builds(&cfg.ci),
        prebuild,
        &cfg.release.artifacts,
        cfg.release.attic.as_ref(),
        cfg.release.tag_prefix,
        cfg.release.notes_source(Platform::Github),
        cfg.release.github.is_some(),
        cfg.ci.nix_setup_action_ref.as_ref(),
    )?])
}

fn run_python(command: &InitCiCommand) -> Result<()> {
    let current_dir = std::env::current_dir().context("reading current directory")?;
    let root = python::find_project_root(&current_dir)?;
    let workspace_root = root.as_path();
    let cfg = ProjectConfig::load(workspace_root)?;
    if cfg.ci.nix_build.only {
        return run_nix_only_at(command, workspace_root);
    }
    python::load_project(workspace_root)?;

    if command.workspace || !command.packages.is_empty() {
        bail!("Python uv CI does not support --workspace or --package");
    }
    if !cfg.ci.target_smokes.is_empty() {
        bail!("[[ci.target_smokes]] is not supported for Python uv CI");
    }
    if !cfg.ci.native_tests.is_empty() {
        bail!("[[ci.native_tests]] is not supported for Python uv CI");
    }
    if command.with_homebrew
        || command.with_chocolatey
        || command.with_scoop
        || command.with_jetbrains
        || command.with_artifacts == Some(true)
        || command.publish_crates == Some(true)
        || command.coordinated_publish.is_some()
        || command.publish_strategy.is_some()
        || !cfg.ci.required_gates.is_empty()
        || !cfg.ci.manual_gates.is_empty()
    {
        bail!("Python uv CI currently supports CI only, not release packaging workflows");
    }
    if command.with_nextest == Some(true)
        || command.with_msrv == Some(true)
        || command.with_audit == Some(true)
        || command.with_deny == Some(true)
        || command.with_docs == Some(true)
    {
        bail!("Rust-specific CI options are not supported for Python uv projects");
    }
    let provider = command
        .ci_provider
        .or(cfg.ci.provider)
        .unwrap_or(CiProvider::Actions);
    let platform = command
        .platform
        .or(cfg.ci.platform)
        .unwrap_or(Platform::Forgejo);
    if platform == Platform::Gitlab {
        return run_nix_only(command);
    }
    let backend = CiBackend::from_parts(provider, platform)?;
    cfg.ci.validate_effective_backend(provider, platform)?;
    ci::custody::validate_backend(&cfg.ci, provider, platform)?;
    crate::render::workflow_templates::validate_backend(&cfg.ci, provider, platform)?;
    validate_review_policy_backend(&cfg, platform, provider)?;
    if backend.provider() == CiProvider::Crow {
        return run_crow_python(command, workspace_root, &cfg, platform);
    }
    let workflow_snapshots = workflow_snapshots_for_platform(workspace_root, platform)?;
    let inferred_pages = if command.primary_only {
        None
    } else {
        infer_pages_from_workflows(
            workspace_root,
            platform,
            &cfg,
            &workflow_snapshots,
            command.pages_repo.as_deref(),
        )?
    };
    let inference = CiInference::from_workflows(&workflow_snapshots)?;
    let mut cli_overrides = ci_cli_overrides(command);
    if cli_overrides.runtime.is_none() && cfg.ci.runtime.is_none() {
        cli_overrides.runtime = Some(RuntimeChoice::Nix);
    }
    let resolved =
        ResolvedCiInputs::resolve(workspace_root, &cfg, &cli_overrides, Some(&inference))?;
    if resolved.runtime != Runtime::Nix {
        bail!("Python uv CI generation requires --runtime nix");
    }
    validate_runner(resolved.runner.as_deref())?;

    let explicit_runners_cover_required = runner_overrides_cover_required_runners(&resolved, false);
    let user_config = UserConfig::load().or_else(|err| {
        if platform == Platform::Github || explicit_runners_cover_required {
            Ok(UserConfig::default())
        } else {
            Err(err)
        }
    })?;
    let omnix_ref = command
        .omnix_ref
        .clone()
        .or_else(|| user_config.ci.tools.omnix.r#ref.clone())
        .unwrap_or_else(|| resolved.omnix_ref.clone());
    let options = resolved.ci_options(&cfg, false, omnix_ref.clone());
    let runners = if resolved.runner_profile.is_some() {
        if let Some(label) = resolved.runner.as_deref() {
            ci::k8s_profile::hosted_ubuntu_fallback_for_label(label)?;
        }
        UserConfig::default().resolve_ci_runners(
            platform,
            resolved.runtime,
            resolved.runner.as_deref(),
            resolved.windows_runner.as_deref(),
            false,
        )?
    } else {
        user_config.resolve_ci_runners(
            platform,
            resolved.runtime,
            resolved.runner.as_deref(),
            resolved.windows_runner.as_deref(),
            false,
        )?
    };
    let persisted_runner =
        self_check_runner_override(resolved.runner.as_deref(), &runners.ci).map(str::to_owned);
    let with_pypi_publish = resolved.with_pypi_publish;
    let mut files = vec![ci::python_ci_file(
        platform,
        resolved.runtime,
        &runners.ci,
        &options,
        &cfg.flake.expected_outputs.checks,
        &cfg.ci.components,
    )?];
    if provider == CiProvider::Actions
        && cfg.ci_owns_nix_build_matrix(platform)
        && !options.nix_builds.is_empty()
    {
        files.push(ci::nix_build_matrix_file_with_k8s_profile(
            platform,
            &runners.ci,
            &options.nix_builds,
            &options.extra_setup,
            &options.ci_nix_substituters,
            &options.ci_nix_trusted_public_keys,
            &cfg.ci.nix_build,
            cfg.ci.nix_setup_action_ref.as_ref(),
            cfg.ci.k8s_profile_context(),
        )?);
    }
    files.extend(prebuild_files(&cfg, cfg.ci.crow.format)?);
    if !command.primary_only && with_pypi_publish {
        files.push(ci::python_publish_file(
            platform,
            resolved.runtime,
            &runners.ci,
            &options,
        )?);
    }
    let pages = if command.primary_only {
        None
    } else {
        codeberg_pages_options(&cfg, command, inferred_pages.as_ref())?
    };
    if let Some(pages) = &pages {
        let pages_runner = pages_runner_from_snapshots(
            command.runner.as_deref(),
            &workflow_snapshots,
            &runners.ci,
        )?;
        files.push(ci::pages_file_with_nix_setup(
            platform,
            &pages_runner,
            pages,
            cfg.ci.nix_setup_action_ref.as_ref(),
        )?);
    }
    let mut persisted_ci =
        resolved.persisted_ci(&cfg, platform, false, &omnix_ref, persisted_runner, None);
    persisted_ci.provider = Some(provider);
    if command.with_codeberg_pages {
        persisted_ci.pages = Some(codeberg_pages_config(pages.as_ref())?);
    } else if let Some(pages) = cfg.ci.pages.clone().or(inferred_pages) {
        persisted_ci.pages = Some(pages);
    }
    let persisted_in_simit_toml =
        workspace_root.join("simit.toml").exists() && cfg.ci == persisted_ci;
    let check_message = format!(
        "CI workflows are not up to date; run `{}`",
        render_regeneration_command(
            command,
            backend,
            &resolved,
            false,
            false,
            &omnix_ref,
            persisted_in_simit_toml,
        )
    );

    if command.check {
        reconcile_ci_files(workspace_root, files, &check_message, command, None)?;
        if command.primary_only {
            Ok(())
        } else {
            upgrade::update_readme_badges_if_present(workspace_root, true, command.diff)
        }
    } else {
        reconcile_ci_files(
            workspace_root,
            files,
            &check_message,
            command,
            Some(&persisted_ci),
        )?;
        if command.primary_only || command.plan_json {
            return Ok(());
        }
        if ProjectConfig::can_persist_ci(workspace_root)? {
            ProjectConfig::write_ci(workspace_root, &persisted_ci)?;
        }
        upgrade::update_readme_badges_if_present(workspace_root, false, false)?;
        registry::touch_current_project_or_warn([("ci", FeatureStatus::Managed)]);
        Ok(())
    }
}

fn run_crow(
    command: &InitCiCommand,
    metadata: &cargo::Metadata,
    workspace_root: &Path,
    cfg: &ProjectConfig,
    platform: Platform,
) -> Result<()> {
    let snapshots = workflow_snapshots_for_crow(workspace_root)?;
    let inference = CiInference::from_workflows(&snapshots)?;
    let cli_overrides = ci_cli_overrides(command);
    let resolved =
        ResolvedCiInputs::resolve(workspace_root, cfg, &cli_overrides, Some(&inference))?;
    let aggregate = resolved.workspace_strategy == crate::cli::WorkspaceStrategy::Aggregate;
    if resolved.publish_strategy == crate::config::PublishStrategy::Coordinated {
        bail!(
            "coordinated workspace publication is only supported for Actions workflows on GitHub in v1"
        );
    }
    if !resolved.required_gates.is_empty() {
        bail!("required gates are only supported for Actions workflows in v1");
    }
    let packages = cargo::select_packages(metadata, &resolved.packages, resolved.workspace)?;
    let windows_packagers = command.with_chocolatey || command.with_scoop;
    let with_artifacts = resolved.with_artifacts || command.with_homebrew || windows_packagers;
    let publish_crates = resolved.publish_crates || with_artifacts;
    if aggregate && publish_crates {
        bail!("aggregate workspace CI cannot be combined with crate or platform publishing");
    }
    let omnix_ref = resolved.omnix_ref.clone();
    let mut crow = cfg.ci.crow.clone();
    if let Some(format) = command.crow_format {
        crow.format = format;
    }
    crow.validate_runtime(resolved.runtime)?;
    crow.validate_step_runners(!resolved.step_runners.is_empty())?;
    let runners = crow_runners(&resolved, windows_packagers);
    let step_runners = resolved
        .step_runners
        .iter()
        .map(|(step, label)| {
            (
                step.clone(),
                ResolvedRunner {
                    name: None,
                    labels: vec![label.clone()],
                },
            )
        })
        .collect::<BTreeMap<_, _>>();
    let self_check = metadata
        .packages
        .iter()
        .any(|package| package.name == "simit");
    let mut options = resolved.ci_options(cfg, with_artifacts, omnix_ref);
    crate::ci_resolution::apply_cargo_metadata(&mut options, metadata)?;
    options.publish_crates = publish_crates;
    let multi_package_workspace = metadata.workspace_members.len() > 1 && !aggregate;
    let aggregate_package = crate::ci_resolution::crow_aggregate_package(&options, &packages);
    let generation_packages = if aggregate {
        aggregate_package.into_iter().collect::<Vec<_>>()
    } else {
        packages.iter().collect::<Vec<_>>()
    };
    let mut files = Vec::new();
    for (index, package) in generation_packages.into_iter().enumerate() {
        let homebrew = if command.with_homebrew {
            Some(homebrew_options(cfg, &command.homebrew, package)?)
        } else {
            None
        };
        let chocolatey = if command.with_chocolatey {
            Some(chocolatey_options(cfg, &command.chocolatey, package)?)
        } else {
            None
        };
        let scoop = if command.with_scoop {
            Some(scoop_options(cfg, &command.scoop, package)?)
        } else {
            None
        };
        let package_options = CiOptions {
            repository_checks: index == 0,
            package_scoped: multi_package_workspace,
            homebrew,
            chocolatey,
            scoop,
            ..options.clone()
        };
        let render_files = if command.primary_only {
            ci::primary_files
        } else {
            ci::files
        };
        files.extend(render_files(ci::FilesRequest {
            provider: CiProvider::Crow,
            platform,
            crow: &crow,
            runtime: resolved.runtime,
            package,
            file_suffix: multi_package_workspace.then_some(package.name.as_str()),
            self_check: SelfCheckOptions {
                enabled: self_check && index == 0,
                release: cfg.release.github.is_some() || cfg.release.codeberg.is_some(),
                runner_override: resolved.runner.as_deref(),
                windows_runner_override: resolved.windows_runner.as_deref(),
                packages: &resolved.packages,
                workspace: resolved.workspace,
            },
            runners: &runners,
            options: package_options,
            step_runners: &step_runners,
        })?);
    }
    if !command.primary_only
        && let Some(package) = aggregate_package.or_else(|| packages.first())
    {
        files.extend(crate::render::crow::manual_gate_files(
            &crow,
            resolved.runtime,
            package,
            &runners.ci,
            &cfg.ci.manual_gates,
        )?);
    }

    if !command.primary_only
        && resolved.with_pypi_publish
        && cargo::has_pyo3_dep(&metadata.packages)
    {
        files.push(crate::render::crow::maturin_publish_file(
            crow.format,
            &crow,
            &runners.ci,
            &options,
            &python::maturin_pyproject_dir(workspace_root)?,
        )?);
    }
    cfg.validate_crow_prebuild_beside(CiProvider::Crow)?;
    files.extend(prebuild_files(cfg, crow.format)?);

    let inferred_pages = infer_codeberg_pages_from_workflows(&snapshots)?;
    let pages = if command.primary_only {
        None
    } else {
        codeberg_pages_options(cfg, command, inferred_pages.as_ref())?
    };
    if let Some(pages) = &pages {
        files.push(crate::render::crow::codeberg_pages_file(
            crow.format,
            &crow,
            &runners.ci,
            pages,
        )?);
    }
    if !command.primary_only && (command.with_vscode || cfg.vscode.is_some()) {
        let vscode = vscode_options(cfg)?;
        files.push(crate::render::crow::vscode_extension_file(
            crow.format,
            &crow,
            &runners.release,
            &vscode,
        )?);
    }
    if !command.primary_only && (command.with_jetbrains || cfg.jetbrains.is_some()) {
        let jetbrains = jetbrains_options(cfg)?;
        files.push(crate::render::crow::jetbrains_plugin_file(
            crow.format,
            &crow,
            &runners.release,
            &jetbrains,
        )?);
    }

    let mut persisted_ci = resolved.persisted_ci(
        cfg,
        platform,
        with_artifacts,
        &options.omnix_ref,
        resolved.runner.clone(),
        resolved.windows_runner.clone(),
    );
    persisted_ci.provider = Some(CiProvider::Crow);
    persisted_ci.crow = crow;
    persisted_ci.publish_crates = publish_crates;

    let check_message = format!(
        "Crow CI workflows are not up to date; run `{}`",
        render_regeneration_command(
            command,
            CiBackend::Crow,
            &resolved,
            with_artifacts,
            publish_crates,
            &options.omnix_ref,
            workspace_root.join("simit.toml").exists() && cfg.ci == persisted_ci
        )
    );
    if command.check {
        reconcile_ci_files(workspace_root, files, &check_message, command, None)?;
        Ok(())
    } else {
        reconcile_ci_files(
            workspace_root,
            files,
            "Crow CI workflows",
            command,
            Some(&persisted_ci),
        )?;
        if command.primary_only || command.plan_json {
            return Ok(());
        }
        if ProjectConfig::can_persist_ci(workspace_root)? {
            ProjectConfig::write_ci(workspace_root, &persisted_ci)?;
        }
        upgrade::update_readme_badges_if_present(workspace_root, false, false)?;
        registry::touch_current_project_or_warn([("ci", FeatureStatus::Managed)]);
        Ok(())
    }
}

fn run_crow_python(
    command: &InitCiCommand,
    workspace_root: &Path,
    cfg: &ProjectConfig,
    platform: Platform,
) -> Result<()> {
    if command.workspace || !command.packages.is_empty() {
        bail!("Python uv Crow CI does not support --workspace or --package");
    }
    if command.coordinated_publish.is_some()
        || command.publish_strategy.is_some()
        || !cfg.ci.required_gates.is_empty()
        || !cfg.ci.manual_gates.is_empty()
    {
        bail!(
            "required gates and coordinated publication are only supported for Actions workflows in v1"
        );
    }
    if cfg.ci.crow.check_command.is_some() {
        bail!(
            "[ci.crow].check_command/check_secret are not supported on the Python uv Crow CI path"
        );
    }
    let mut crow = cfg.ci.crow.clone();
    if let Some(format) = command.crow_format {
        crow.format = format;
    }
    let resolved =
        ResolvedCiInputs::resolve(workspace_root, cfg, &ci_cli_overrides(command), None)?;
    let runner = ResolvedRunner {
        name: None,
        labels: vec![
            resolved
                .runner
                .clone()
                .unwrap_or_else(|| "crow-default".to_owned()),
        ],
    };
    let options = resolved.ci_options(cfg, false, resolved.omnix_ref.clone());
    let mut files = vec![crate::render::crow::python_ci_file(
        crow.format,
        &crow,
        &runner,
        &options,
        &cfg.flake.expected_outputs.checks,
        &cfg.ci.components,
    )?];
    if !command.primary_only && resolved.with_pypi_publish {
        files.push(crate::render::crow::python_publish_file(
            crow.format,
            &crow,
            &runner,
            &options,
        )?);
    }
    cfg.validate_crow_prebuild_beside(CiProvider::Crow)?;
    files.extend(prebuild_files(cfg, crow.format)?);
    let mut persisted_ci = resolved.persisted_ci(
        cfg,
        platform,
        false,
        &resolved.omnix_ref,
        resolved.runner.clone(),
        None,
    );
    persisted_ci.provider = Some(CiProvider::Crow);
    persisted_ci.crow = crow;
    persisted_ci.with_pypi_publish = resolved.with_pypi_publish;
    let check_message = format!(
        "Crow Python CI workflows are not up to date; run `{}`",
        render_regeneration_command(
            command,
            CiBackend::Crow,
            &resolved,
            false,
            false,
            &resolved.omnix_ref,
            workspace_root.join("simit.toml").exists() && cfg.ci == persisted_ci
        )
    );
    if command.check {
        reconcile_ci_files(workspace_root, files, &check_message, command, None)?;
    } else {
        reconcile_ci_files(
            workspace_root,
            files,
            "Crow Python CI workflows",
            command,
            Some(&persisted_ci),
        )?;
        if command.primary_only || command.plan_json {
            return Ok(());
        }
        if ProjectConfig::can_persist_ci(workspace_root)? {
            ProjectConfig::write_ci(workspace_root, &persisted_ci)?;
        }
        registry::touch_current_project_or_warn([("ci", FeatureStatus::Managed)]);
    }
    let _ = platform;
    Ok(())
}

fn crow_runners(
    resolved: &ResolvedCiInputs,
    needs_windows: bool,
) -> crate::user_config::ResolvedCiRunners {
    let ci = ResolvedRunner {
        name: None,
        labels: vec![
            resolved
                .runner
                .clone()
                .unwrap_or_else(|| "crow-default".to_owned()),
        ],
    };
    let release = ci.clone();
    let windows = needs_windows.then(|| ResolvedRunner {
        name: None,
        labels: vec![
            resolved
                .windows_runner
                .clone()
                .unwrap_or_else(|| "platform=windows/amd64".to_owned()),
        ],
    });
    crate::user_config::ResolvedCiRunners {
        ci,
        release,
        windows,
    }
}

fn ci_cli_overrides(command: &InitCiCommand) -> CiCliOverrides {
    let step_runner = command
        .step_runner
        .iter()
        .filter_map(|arg| {
            let (step, runner) = arg.split_once('=')?;
            Some((step.to_string(), runner.to_string()))
        })
        .collect();
    CiCliOverrides {
        runtime: command.runtime,
        runner: command.runner.clone(),
        windows_runner: command.windows_runner.clone(),
        step_runner,
        reset_step_runners: command.reset_step_runners,
        granular: command.granular,
        workspace: command.workspace,
        workspace_strategy: command.workspace_strategy,
        publish_strategy: command.publish_strategy.or_else(|| {
            command.coordinated_publish.map(|enabled| {
                if enabled {
                    crate::config::PublishStrategy::Coordinated
                } else {
                    crate::config::PublishStrategy::Members
                }
            })
        }),
        default_publish_strategy: None,
        packages: command.packages.clone(),
        with_nextest: command.with_nextest,
        with_nix_cargo_cache: command.with_nix_cargo_cache,
        nix_flake_check: command.nix_flake_check,
        with_msrv: command.with_msrv,
        with_audit: command.with_audit,
        with_deny: command.with_deny,
        with_docs: command.with_docs,
        with_artifacts: command.with_artifacts,
        with_pypi_publish: command.with_pypi_publish,
        publish_crates: (command.with_homebrew || command.with_chocolatey || command.with_scoop)
            .then_some(true)
            .or(command.publish_crates),
        with_om_ci: command.with_om_ci,
        om_ci_augment: command.om_ci_augment,
        omnix_ref: command.omnix_ref.clone(),
        release_smoke_command: command.release_smoke_command.clone(),
    }
}

pub(crate) fn workflow_snapshots_for_platform(
    workspace_root: &Path,
    platform: Platform,
) -> Result<Vec<WorkflowSnapshot>> {
    let config = ProjectConfig::load(workspace_root)?;
    let workflow_dir = PathBuf::from(platform.workflow_dir());
    let absolute_dir = workspace_root.join(&workflow_dir);
    let entries = match fs::read_dir(&absolute_dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err).with_context(|| format!("reading {}", absolute_dir.display())),
    };

    let mut snapshots = Vec::new();
    for entry in entries {
        let entry =
            entry.with_context(|| format!("reading entry in {}", absolute_dir.display()))?;
        if !entry
            .file_type()
            .with_context(|| format!("reading file type for {}", entry.path().display()))?
            .is_file()
        {
            continue;
        }
        let path = entry.path();
        let Some(extension) = path.extension().and_then(|ext| ext.to_str()) else {
            continue;
        };
        if extension != "yaml" && extension != "yml" {
            continue;
        }
        let content =
            fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
        if generated_workflow_marker_present(&content)
            && !crate::render::workflow_templates::is_template_output(
                &config.ci,
                &workflow_dir.join(entry.file_name()),
                &content,
            )
            && is_ci_managed_workflow_name(&entry.file_name())
            // Manual gates are config-owned; inferring them would add CI gates.
            && entry.file_name() != "manual-gates.yaml"
        {
            snapshots.push(WorkflowSnapshot {
                relative_path: workflow_dir.join(entry.file_name()),
                content,
            });
        }
    }

    snapshots.sort_by(|left, right| left.relative_path.cmp(&right.relative_path));
    Ok(snapshots)
}

pub(crate) fn workflow_snapshots_for_crow(workspace_root: &Path) -> Result<Vec<WorkflowSnapshot>> {
    let workflow_dir = PathBuf::from(".crow");
    let absolute_dir = workspace_root.join(&workflow_dir);
    let entries = match fs::read_dir(&absolute_dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err).with_context(|| format!("reading {}", absolute_dir.display())),
    };

    let mut snapshots = Vec::new();
    for entry in entries {
        let entry =
            entry.with_context(|| format!("reading entry in {}", absolute_dir.display()))?;
        if !entry
            .file_type()
            .with_context(|| format!("reading file type for {}", entry.path().display()))?
            .is_file()
        {
            continue;
        }
        let path = entry.path();
        let Some(extension) = path.extension().and_then(|ext| ext.to_str()) else {
            continue;
        };
        if !matches!(extension, "yaml" | "yml" | "jsonnet") {
            continue;
        }
        let content =
            fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
        if generated_workflow_marker_present(&content) {
            snapshots.push(WorkflowSnapshot {
                relative_path: workflow_dir.join(entry.file_name()),
                content,
            });
        }
    }
    snapshots.sort_by(|left, right| left.relative_path.cmp(&right.relative_path));
    Ok(snapshots)
}

fn generated_workflow_marker_present(content: &str) -> bool {
    ci::is_generated_workflow_marker(content)
}

fn is_review_only_config(cfg: &ProjectConfig) -> bool {
    cfg.review.is_some()
        && cfg.review_policy.is_none()
        && cfg.ci == crate::config::CiConfig::default()
        && cfg.monorepo.is_none()
        && cfg.prebuild.is_none()
}

fn is_review_only_snapshots(snapshots: &[WorkflowSnapshot]) -> bool {
    snapshots
        .iter()
        .all(|snapshot| crate::review::generation::is_review_path(&snapshot.relative_path))
}

pub(crate) fn project_regeneration_command(workspace_root: &Path) -> Result<Option<String>> {
    if let Ok(content) = fs::read_to_string(workspace_root.join(".gitlab-ci.yml"))
        && generated_workflow_marker_present(&content)
    {
        return Ok(Some(
            "simit init ci --platform gitlab --runtime nix".to_owned(),
        ));
    }
    if !workspace_root.join("Cargo.toml").is_file() && workspace_root.join("flake.nix").is_file() {
        for platform in [Platform::Forgejo, Platform::Github] {
            let snapshots = workflow_snapshots_for_platform(workspace_root, platform)?;
            if snapshots.is_empty() {
                continue;
            }
            let cfg = ProjectConfig::load(workspace_root).unwrap_or_default();
            if is_review_only_config(&cfg) && is_review_only_snapshots(&snapshots) {
                return Ok(Some("simit init ci --review-only".to_owned()));
            }
            let mut command = format!(
                "simit init ci --platform {} --runtime nix",
                platform.as_str()
            );
            if platform == Platform::Forgejo
                && cfg.ci.nix_system_runners.is_empty()
                && cfg.ci.runner.is_none()
                && !snapshots
                    .iter()
                    .any(|snapshot| workflow_name(&snapshot.relative_path) != Some("pages"))
                && let Some(runner) = snapshots
                    .iter()
                    .find_map(literal_runner_from_workflow)
                    .filter(|labels| labels.len() == 1)
                    .and_then(|mut labels| labels.pop())
            {
                write!(command, " --runner {}", shell_word(&runner)).expect("write");
            }
            return Ok(Some(command));
        }
    }
    let crow = workflow_snapshots_for_crow(workspace_root)?;
    if !crow.is_empty() {
        let format = if crow.iter().any(|workflow| {
            workflow
                .relative_path
                .extension()
                .is_some_and(|ext| ext == "jsonnet")
        }) {
            " --crow-format jsonnet"
        } else {
            ""
        };
        return Ok(Some(format!("simit init ci --ci-provider crow{format}")));
    }
    let forgejo = workflow_snapshots_for_platform(workspace_root, Platform::Forgejo)?;
    let github = workflow_snapshots_for_platform(workspace_root, Platform::Github)?;
    let (platform, snapshots) = match (forgejo.is_empty(), github.is_empty()) {
        (true, true) => {
            let cfg = ProjectConfig::load(workspace_root)?;
            if cfg.ci.workflow_templates.is_empty() {
                if !crate::ci_audit::has_explicit_ci_config(&cfg) {
                    return Ok(None);
                }
                if is_review_only_config(&cfg) {
                    return Ok(Some("simit init ci --review-only".to_owned()));
                }
                let provider = cfg.ci.provider.unwrap_or_else(|| {
                    if cfg
                        .prebuild
                        .as_ref()
                        .is_some_and(crate::config::PrebuildConfig::runs_on_crow)
                    {
                        CiProvider::Crow
                    } else {
                        CiProvider::Actions
                    }
                });
                if provider == CiProvider::Crow {
                    let format = if cfg.ci.crow.format == CrowWorkflowFormat::Jsonnet {
                        " --crow-format jsonnet"
                    } else {
                        ""
                    };
                    return Ok(Some(format!("simit init ci --ci-provider crow{format}")));
                }
                let platform = cfg
                    .ci
                    .platform
                    .or_else(|| {
                        (cfg.monorepo.is_some()
                            || cfg.review.is_some()
                            || cfg.review_policy.is_some())
                        .then_some(Platform::Github)
                    })
                    .or_else(|| {
                        crate::ci_audit::resolve_forge_identity(workspace_root)
                            .and_then(|identity| identity.forge.as_platform())
                    })
                    .unwrap_or(Platform::Forgejo);
                let mut command = format!("simit init ci --platform {}", platform.as_str());
                if let Some(runtime) = cfg.ci.runtime {
                    let runtime = match runtime {
                        Runtime::Cargo => "cargo",
                        Runtime::Nix => "nix",
                    };
                    write!(command, " --runtime {runtime}").expect("write");
                }
                return Ok(Some(command));
            }
            crate::render::workflow_templates::validate_config(&cfg.ci)?;
            // Template bodies stay outside option inference. Their declared
            // paths still identify the Actions backend needed to restore all
            // missing builtins, for Cargo and Nix-only projects alike.
            let declares = |directory: &str| {
                cfg.ci
                    .workflow_templates
                    .keys()
                    .any(|output| Path::new(output).parent() == Some(Path::new(directory)))
            };
            let platform = match (
                declares(".forgejo/workflows"),
                declares(".github/workflows"),
            ) {
                (true, false) => Platform::Forgejo,
                (false, true) => Platform::Github,
                _ => bail!("mixed workflow template platforms in configuration"),
            };
            if cfg
                .ci
                .platform
                .is_some_and(|configured| configured != platform)
            {
                bail!("workflow template platform differs from the configured CI platform");
            }
            return Ok(Some(format!(
                "simit init ci --platform {} --ci-provider actions",
                platform.as_str()
            )));
        }
        (false, true) => (Platform::Forgejo, forgejo),
        (true, false) => (Platform::Github, github),
        (false, false) => bail!("mixed generated CI platforms in workflow tree"),
    };

    let cfg = ProjectConfig::load(workspace_root)?;
    if is_review_only_config(&cfg) && is_review_only_snapshots(&snapshots) {
        return Ok(Some("simit init ci --review-only".to_owned()));
    }
    let inference = CiInference::from_workflows(&snapshots)?;
    let mut resolved = ResolvedCiInputs::resolve(
        workspace_root,
        &cfg,
        &CiCliOverrides::default(),
        Some(&inference),
    )?;
    let metadata = cargo::cargo_metadata(&cargo::find_manifest(workspace_root)?)?;
    if metadata.workspace_members.len() > 1 && resolved.packages.is_empty() {
        resolved.workspace = true;
    }
    let with_homebrew = snapshots
        .iter()
        .any(|workflow| workflow.content.contains("name: Publish Homebrew tap"));
    let with_chocolatey = snapshots.iter().any(|workflow| {
        workflow
            .content
            .contains("name: Publish Chocolatey package")
    });
    let with_scoop = snapshots
        .iter()
        .any(|workflow| workflow.content.contains("name: Publish Scoop bucket"));
    let windows_packagers = with_chocolatey || with_scoop;
    let with_artifacts = resolved.with_artifacts || with_homebrew || windows_packagers;
    let publish_crates =
        resolved.publish_crates || with_artifacts || with_homebrew || windows_packagers;
    let inferred_pages =
        infer_pages_from_workflows(workspace_root, platform, &cfg, &snapshots, None)?;
    let command = InitCiCommand {
        plan_json: false,
        primary_only: false,
        pages_only: false,
        prebuild_only: false,
        review_only: false,
        packages: Vec::new(),
        workspace: false,
        workspace_strategy: None,
        coordinated_publish: None,
        publish_strategy: None,
        platform: Some(platform),
        ci_provider: Some(CiProvider::Actions),
        crow_format: None,
        runtime: None,
        runner: None,
        windows_runner: None,
        granular: resolved.granular,
        maintainer_key: None,
        maintainers_gpg: None,
        release_smoke_command: None,
        check: false,
        diff: false,
        with_nextest: None,
        with_nix_cargo_cache: None,
        nix_flake_check: None,
        with_msrv: None,
        with_audit: None,
        with_deny: None,
        with_docs: None,
        with_om_ci: None,
        om_ci_augment: None,
        omnix_ref: None,
        step_runner: Vec::new(),
        reset_step_runners: false,
        with_artifacts: None,
        with_homebrew,
        with_chocolatey,
        with_scoop,
        homebrew: HomebrewOverridesArgs {
            name: None,
            tap: None,
            binary: Vec::new(),
            description: None,
            homepage: None,
            license: None,
            download_repo: None,
            archive_pattern: None,
            no_platform: Vec::new(),
        },
        chocolatey: ChocolateyOverridesArgs {
            name: None,
            id: None,
            title: None,
            authors: None,
            description: None,
            summary: None,
            project_url: None,
            license_url: None,
            icon_url: None,
            package_source_url: None,
            docs_url: None,
            bug_tracker_url: None,
            project_source_url: None,
            tags: None,
            release_notes_url: None,
            download_repo: None,
            archive_pattern: None,
            push_source: None,
        },
        scoop: ScoopOverridesArgs {
            name: None,
            bucket: None,
            description: None,
            homepage: None,
            license: None,
            download_repo: None,
            archive_pattern: None,
            binary: Vec::new(),
            no_arch: Vec::new(),
        },
        with_pypi_publish: None,
        publish_crates: publish_crates.then_some(true),
        with_codeberg_pages: inferred_pages.is_some(),
        pages_repo: inferred_pages.as_ref().map(|pages| pages.repo.clone()),
        pages_canonical_domain: inferred_pages
            .as_ref()
            .and_then(|pages| pages.canonical_domain.clone()),
        pages_site_output: inferred_pages
            .as_ref()
            .map(|pages| pages.site_output.clone()),
        pages_token_secret: inferred_pages
            .as_ref()
            .map(|pages| pages.token_secret.clone()),
        pages_source_branch: inferred_pages
            .as_ref()
            .map(|pages| pages.source_branch.clone()),
        pages_deploy_app: inferred_pages
            .as_ref()
            .map(|pages| pages.deploy_app.clone()),
        with_vscode: cfg.vscode.is_some(),
        with_jetbrains: cfg.jetbrains.is_some(),
    };

    let persisted_in_simit_toml = persisted_ci_matches_simit_toml(
        &command,
        workspace_root,
        &cfg,
        &resolved,
        with_artifacts,
        publish_crates,
    )
    .unwrap_or_default();
    let mut rendered = render_regeneration_command(
        &command,
        CiBackend::Actions { platform },
        &resolved,
        with_artifacts,
        publish_crates,
        &resolved.omnix_ref,
        persisted_in_simit_toml,
    );
    let verify_flags = regeneration_verify_flags(&cfg, &inference, windows_packagers);
    if !verify_flags.is_empty() {
        rendered.push_str(" # verify ");
        rendered.push_str(&verify_flags.join(" "));
    }
    Ok(Some(rendered))
}

pub(crate) fn render_regeneration_command(
    command: &InitCiCommand,
    backend: CiBackend,
    resolved: &ResolvedCiInputs,
    with_artifacts: bool,
    publish_crates: bool,
    omnix_ref: &str,
    persisted_in_simit_toml: bool,
) -> String {
    if persisted_in_simit_toml {
        return regeneration_base(command, backend);
    }

    let mut args = vec![regeneration_base(command, backend)];

    if resolved.runtime != Runtime::Cargo || command.runtime.is_some() {
        args.push("--runtime".to_owned());
        args.push(runtime_as_str(resolved.runtime).to_owned());
    }
    if resolved.granular {
        args.push("--granular".to_owned());
    }
    if let Some(runner) = &resolved.runner {
        args.push("--runner".to_owned());
        args.push(shell_word(runner));
    }
    if let Some(runner) = &resolved.windows_runner {
        args.push("--windows-runner".to_owned());
        args.push(shell_word(runner));
    }
    if resolved.workspace {
        args.push("--workspace".to_owned());
    }
    if resolved.workspace_strategy == crate::cli::WorkspaceStrategy::Aggregate {
        args.push("--workspace-strategy".to_owned());
        args.push("aggregate".to_owned());
    }
    for package in &resolved.packages {
        args.push("--package".to_owned());
        args.push(shell_word(package));
    }
    if resolved.with_nextest {
        args.push("--with-nextest".to_owned());
    }
    if resolved.with_nix_cargo_cache {
        args.push("--with-nix-cargo-cache".to_owned());
    }
    if resolved.nix_flake_check_override().is_some() || command.nix_flake_check.is_some() {
        let enabled = resolved.nix_flake_check;
        args.push(format!("--nix-flake-check={enabled}"));
    }
    if resolved.with_msrv {
        args.push("--with-msrv".to_owned());
    }
    if resolved.with_audit {
        args.push("--with-audit".to_owned());
    }
    if resolved.with_deny {
        args.push("--with-deny".to_owned());
    }
    if resolved.with_docs {
        args.push("--with-docs".to_owned());
    }
    if with_artifacts {
        args.push("--with-artifacts".to_owned());
    }
    if publish_crates {
        args.push("--publish-crates".to_owned());
    }
    if resolved.publish_strategy == crate::config::PublishStrategy::Coordinated {
        args.push("--coordinated-publish".to_owned());
    }
    if resolved.publish_strategy == crate::config::PublishStrategy::ReleasePlz {
        args.push("--publish-strategy release-plz".to_owned());
    }
    if resolved.with_pypi_publish {
        args.push("--with-pypi-publish".to_owned());
    }
    match resolved.om_ci {
        OmCiMode::Off => {}
        OmCiMode::Replace => args.push("--with-om-ci".to_owned()),
        OmCiMode::Augment => args.push("--om-ci-augment".to_owned()),
    }
    if resolved.om_ci != OmCiMode::Off && omnix_ref != OMNIX_REF_DEFAULT {
        args.push("--omnix-ref".to_owned());
        args.push(shell_word(omnix_ref));
    }
    if command.with_homebrew {
        args.push("--with-homebrew".to_owned());
        push_optional_arg(
            &mut args,
            "--homebrew-name",
            command.homebrew.name.as_deref(),
        );
        push_optional_arg(&mut args, "--homebrew-tap", command.homebrew.tap.as_deref());
        for binary in &command.homebrew.binary {
            args.push("--homebrew-binary".to_owned());
            args.push(shell_word(binary));
        }
        push_optional_arg(
            &mut args,
            "--homebrew-description",
            command.homebrew.description.as_deref(),
        );
        push_optional_arg(
            &mut args,
            "--homebrew-homepage",
            command.homebrew.homepage.as_deref(),
        );
        push_optional_arg(
            &mut args,
            "--homebrew-license",
            command.homebrew.license.as_deref(),
        );
        push_optional_arg(
            &mut args,
            "--homebrew-download-repo",
            command.homebrew.download_repo.as_deref(),
        );
        push_optional_arg(
            &mut args,
            "--homebrew-archive-pattern",
            command.homebrew.archive_pattern.as_deref(),
        );
        for platform in &command.homebrew.no_platform {
            args.push("--homebrew-no-platform".to_owned());
            args.push(shell_word(platform));
        }
    }
    if command.with_chocolatey {
        args.push("--with-chocolatey".to_owned());
    }
    if command.with_scoop {
        args.push("--with-scoop".to_owned());
    }
    if command.with_codeberg_pages {
        args.push("--with-codeberg-pages".to_owned());
        push_optional_arg(&mut args, "--pages-repo", command.pages_repo.as_deref());
        push_optional_arg(
            &mut args,
            "--pages-canonical-domain",
            command.pages_canonical_domain.as_deref(),
        );
        push_optional_arg(
            &mut args,
            "--pages-site-output",
            command.pages_site_output.as_deref(),
        );
        push_optional_arg(
            &mut args,
            "--pages-token-secret",
            command.pages_token_secret.as_deref(),
        );
        push_optional_arg(
            &mut args,
            "--pages-source-branch",
            command.pages_source_branch.as_deref(),
        );
        push_optional_arg(
            &mut args,
            "--pages-deploy-app",
            command.pages_deploy_app.as_deref(),
        );
    }
    if command.with_vscode {
        args.push("--with-vscode".to_owned());
    }
    if command.with_jetbrains {
        args.push("--with-jetbrains".to_owned());
    }

    args.join(" ")
}

fn regeneration_base(command: &InitCiCommand, backend: CiBackend) -> String {
    let mut args = format!(
        "simit init ci --platform {} --ci-provider {}",
        backend.platform().as_str(),
        match backend.provider() {
            CiProvider::Actions => "actions",
            CiProvider::Crow => "crow",
        }
    );
    if command.primary_only {
        args.push_str(" --primary-only");
    }
    if let Some(format) = command.crow_format {
        args.push_str(match format {
            CrowWorkflowFormat::Yaml => " --crow-format yaml",
            CrowWorkflowFormat::Jsonnet => " --crow-format jsonnet",
        });
    }
    args
}

fn persisted_ci_matches_simit_toml(
    command: &InitCiCommand,
    workspace_root: &Path,
    cfg: &ProjectConfig,
    resolved: &ResolvedCiInputs,
    with_artifacts: bool,
    publish_crates: bool,
) -> Result<bool> {
    if !workspace_root.join("simit.toml").exists() {
        return Ok(false);
    }

    let windows_packagers = command.with_chocolatey || command.with_scoop;
    let explicit_runners_cover_required =
        runner_overrides_cover_required_runners(resolved, windows_packagers);
    let user_config = UserConfig::load().or_else(|err| {
        if command.platform.unwrap_or(Platform::Forgejo) == Platform::Github
            || explicit_runners_cover_required
        {
            Ok(UserConfig::default())
        } else {
            Err(err)
        }
    })?;
    let runners = user_config.resolve_ci_runners(
        command.platform.unwrap_or(Platform::Forgejo),
        resolved.runtime,
        resolved.runner.as_deref(),
        resolved.windows_runner.as_deref(),
        windows_packagers,
    )?;
    let persisted_runner =
        self_check_runner_override(resolved.runner.as_deref(), &runners.ci).map(str::to_owned);
    let persisted_windows_runner = runners.windows.as_ref().and_then(|runner| {
        self_check_runner_override(resolved.windows_runner.as_deref(), runner).map(str::to_owned)
    });
    let persisted_ci = resolved.persisted_ci(
        cfg,
        command.platform.unwrap_or(Platform::Forgejo),
        with_artifacts,
        &resolved.omnix_ref,
        persisted_runner,
        persisted_windows_runner,
    );
    let mut persisted_ci = persisted_ci;
    persisted_ci.publish_crates = publish_crates;
    if cfg.ci.pages.is_some() {
        persisted_ci.pages.clone_from(&cfg.ci.pages);
    }
    if cfg.ci.all_features.is_none() {
        persisted_ci.all_features = None;
    }
    if !cfg.ci.unit_tests_only {
        persisted_ci.unit_tests_only = false;
    }
    Ok(cfg.ci == persisted_ci)
}

fn regeneration_verify_flags(
    cfg: &ProjectConfig,
    inference: &CiInference,
    windows_packagers: bool,
) -> Vec<&'static str> {
    let mut flags = Vec::new();
    if cfg.ci.runner.is_none() && inference.runner.is_none() {
        flags.push("--runner");
    }
    if windows_packagers && cfg.ci.windows_runner.is_none() && inference.windows_runner.is_none() {
        flags.push("--windows-runner");
    }
    flags
}

fn runtime_as_str(runtime: Runtime) -> &'static str {
    match runtime {
        Runtime::Cargo => "cargo",
        Runtime::Nix => "nix",
    }
}

fn push_optional_arg(args: &mut Vec<String>, flag: &str, value: Option<&str>) {
    if let Some(value) = value {
        args.push(flag.to_owned());
        args.push(shell_word(value));
    }
}

fn shell_word(value: &str) -> String {
    if value
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '/' | '.' | '_' | '-' | ':' | '='))
    {
        value.to_owned()
    } else {
        format!("'{}'", value.replace('\'', "'\"'\"'"))
    }
}

fn maybe_push_deny_template(
    workspace_root: &Path,
    with_deny: bool,
    check: bool,
    files: &mut Vec<project::GeneratedFile>,
) {
    if !with_deny || check || workspace_root.join("deny.toml").exists() {
        return;
    }

    files.push(project::GeneratedFile {
        relative_path: PathBuf::from("deny.toml"),
        content: ci::deny_toml(),
    });
}

/// `persisted` is the `[ci]` table a write would persist; plan mode emits it as
/// a patch instead, so a plan never writes project config.
fn reconcile_ci_files(
    workspace_root: &Path,
    mut files: Vec<project::GeneratedFile>,
    message: &str,
    command: &InitCiCommand,
    persisted: Option<&crate::config::CiConfig>,
) -> Result<()> {
    let config = ProjectConfig::load(workspace_root)?;
    if command.primary_only {
        crate::render::workflow_templates::validate_plan(workspace_root, &config.ci, &files)?;
        // The renderer has selected primary outputs explicitly. A template's
        // declared or historical ownership outranks the legacy builtin basename.
        let obsolete = project::obsolete_generated_workflows(
            workspace_root,
            &files,
            is_primary_ci_workflow_name,
        )?;
        let mut primary_obsolete = Vec::new();
        for path in obsolete {
            let content = fs::read_to_string(workspace_root.join(&path))?;
            if !crate::render::workflow_templates::is_template_output(&config.ci, &path, &content) {
                primary_obsolete.push(path);
            }
        }
        if command.plan_json {
            return project::CiUpdatePlan::new(files, primary_obsolete, vec![]).print();
        }
        return project::reconcile_generated_files(
            workspace_root,
            &files,
            &primary_obsolete,
            message,
            command.check,
            command.diff,
        );
    }
    if config.ci.local_gate {
        // Derived from the rendered workflows, so it must precede the extras below.
        let script = ci::local::local_gate_script(&files, &config.ci)?;
        files.push(script);
    }
    if let Some(review) = config.review.as_ref() {
        files.extend(crate::review::generation::files(review)?);
    }
    if let Some(policy) = config.review_policy.as_ref() {
        files.push(crate::render::review_policy::file(policy)?);
    }
    if let Some(custody) = config.ci.custody.as_ref() {
        files.push(ci::custody::file(custody)?);
    }
    crate::render::workflow_templates::append(workspace_root, &config.ci, &mut files)?;
    let mut obsolete =
        project::obsolete_generated_workflows(workspace_root, &files, is_ci_managed_workflow_name)?;
    for path in [
        crate::render::release_plz::CONFIG,
        crate::render::release_plz::HELPER,
        ci::local::LOCAL_GATE_PATH,
    ] {
        if !files
            .iter()
            .any(|file| file.relative_path == Path::new(path))
            && let Ok(content) = fs::read_to_string(workspace_root.join(path))
            && ci::is_generated_workflow_marker(&content)
        {
            obsolete.push(PathBuf::from(path));
        }
    }
    obsolete.extend(crate::render::workflow_templates::obsolete(
        workspace_root,
        &files,
    )?);
    obsolete.sort();
    obsolete.dedup();
    if files
        .iter()
        .any(|file| file.relative_path == Path::new(crate::render::release_plz::CONFIG))
    {
        crate::render::release_plz::validate_migration(workspace_root, &config, &files, &obsolete)?;
    }
    if command.plan_json {
        // A created deny.toml is project policy from then on, not generator-owned.
        let (mut patches, files): (Vec<_>, Vec<_>) = files
            .into_iter()
            .partition(|file| file.relative_path == Path::new("deny.toml"));
        if let Some(ci) = persisted
            && (command.platform.is_some()
                || command.ci_provider.is_some()
                || ProjectConfig::can_persist_ci(workspace_root)?)
        {
            patches.extend(ProjectConfig::render_ci(workspace_root, ci)?);
        }
        return project::CiUpdatePlan::new(files, obsolete, patches).print();
    }
    project::reconcile_generated_files(
        workspace_root,
        &files,
        &obsolete,
        message,
        command.check,
        command.diff,
    )
}

pub(crate) fn is_primary_ci_workflow_name(name: &std::ffi::OsStr) -> bool {
    let Some(name) = name.to_str() else {
        return false;
    };
    matches!(
        name,
        ".gitlab-ci.yml"
            | "build.yaml"
            | "build.yml"
            | "build.jsonnet"
            | "ci.yaml"
            | "ci.yml"
            | "ci.jsonnet"
            | "nix-builds.yaml"
            | "nix-builds.yml"
            | "prebuild.yaml"
            | "prebuild.yml"
            | "prebuild.jsonnet"
            | "qualify.yaml"
            | "qualify.yml"
            | "qualify.jsonnet"
    ) || ["ci-", "build-", "nix-builds-", "prebuild-", "qualify-"]
        .iter()
        .any(|prefix| {
            name.starts_with(prefix)
                && [".yaml", ".yml", ".jsonnet"]
                    .iter()
                    .any(|suffix| name.ends_with(suffix))
        })
}

fn validate_review_policy_backend(
    config: &ProjectConfig,
    platform: Platform,
    provider: CiProvider,
) -> Result<()> {
    if config.review_policy.is_some()
        && (platform != Platform::Github || provider != CiProvider::Actions)
    {
        bail!("[review_policy] requires the effective CI backend to be GitHub Actions");
    }
    Ok(())
}

fn obsolete_nix_workflows(
    workspace_root: &Path,
    platform: Platform,
    expected: &BTreeSet<PathBuf>,
) -> Vec<PathBuf> {
    let workflow_dir = PathBuf::from(platform.workflow_dir());
    let mut obsolete = Vec::new();
    let mut crow_prebuilds = [
        "prebuild.yaml",
        "prebuild.jsonnet",
        "qualify.yaml",
        "qualify.jsonnet",
    ]
    .map(|name| Path::new(".crow").join(name))
    .to_vec();
    if let Ok(entries) = fs::read_dir(workspace_root.join(".crow")) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            if name.to_str().is_some_and(|name| {
                name.starts_with("prebuild-qualify-")
                    && name
                        .rsplit_once('.')
                        .is_some_and(|(_, ext)| matches!(ext, "yaml" | "jsonnet"))
            }) {
                crow_prebuilds.push(Path::new(".crow").join(name));
            }
        }
    }
    for relative in [
        "nix-builds.yaml",
        "nix-builds.yml",
        "prebuild.yaml",
        "prebuild.yml",
    ]
    .map(|name| workflow_dir.join(name))
    .into_iter()
    .chain(crow_prebuilds)
    {
        if expected.contains(&relative) {
            continue;
        }
        let path = workspace_root.join(&relative);
        let Ok(content) = fs::read_to_string(&path) else {
            continue;
        };
        if generated_workflow_marker_present(&content) {
            obsolete.push(relative);
        }
    }
    obsolete.sort();
    obsolete
}

pub(crate) fn is_ci_managed_workflow_name(name: &std::ffi::OsStr) -> bool {
    let Some(name) = name.to_str() else {
        return false;
    };
    matches!(
        name,
        "build.yaml"
            | "review-policy.yaml"
            | "build.yml"
            | "build.jsonnet"
            | "ci.yaml"
            | "ci.yml"
            | "ci.jsonnet"
            | "publish-crate.yaml"
            | "publish-crate.yml"
            | "publish-workspace.yaml"
            | "publish-workspace.yml"
            | "trusted-publish-workspace.yaml"
            | "trusted-publish-workspace.yml"
            | "release-plz.yaml"
            | "release-plz.yml"
            | "trusted-publish-crate.yaml"
            | "trusted-publish-crate.yml"
            | "release-artifacts.yaml"
            | "release-artifacts.yml"
            | "release-qualification.yaml"
            | "nix-builds.yaml"
            | "nix-builds.yml"
            | "producer-custody.yaml"
            | "manual-gates.yaml"
            | "target-smokes.yaml"
            | "native-tests.yaml"
            | "prebuild.yaml"
            | "prebuild.yml"
            | "prebuild.jsonnet"
            | "qualify.yaml"
            | "qualify.yml"
            | "qualify.jsonnet"
            | "pages.yaml"
            | "pages.yml"
            | "publish-pypi.yaml"
            | "publish-pypi.yml"
            | "publish-vscode-extension.yaml"
            | "publish-vscode-extension.yml"
            | "publish-jetbrains-plugin.yaml"
            | "publish-jetbrains-plugin.yml"
    ) || name.starts_with("build-")
        || name.starts_with("manual-")
        || name.starts_with("ci-")
        || name.starts_with("nix-builds-")
        || name.starts_with("prebuild-")
        || name.starts_with("publish-crate-")
        || name.starts_with("trusted-publish-crate-")
        || name.starts_with("publish-pypi-")
        || name.starts_with("publish-python-")
        || name.starts_with("publish-npm-")
        || name.starts_with("trusted-publish-python-")
        || name.starts_with("trusted-publish-npm-")
        || name.starts_with("release-artifacts-")
}

fn workflow_name(path: &Path) -> Option<&str> {
    path.file_stem().and_then(|stem| stem.to_str())
}

fn runner_overrides_cover_required_runners(
    resolved: &ResolvedCiInputs,
    windows_packagers: bool,
) -> bool {
    resolved.runner.is_some() && (!windows_packagers || resolved.windows_runner.is_some())
}

fn self_check_runner_override<'a>(
    explicit: Option<&'a str>,
    resolved: &'a ResolvedRunner,
) -> Option<&'a str> {
    explicit.or_else(|| {
        if resolved.labels.len() == 1 {
            Some(resolved.labels[0].as_str())
        } else {
            None
        }
    })
}

fn codeberg_pages_options(
    cfg: &ProjectConfig,
    command: &InitCiCommand,
    inferred: Option<&CodebergPagesConfig>,
) -> Result<Option<CodebergPagesOptions>> {
    if !command.with_codeberg_pages && cfg.ci.pages.is_none() && inferred.is_none() {
        return Ok(None);
    }

    let resolved = resolve_codeberg_pages(cfg, command, inferred)?;
    Ok(Some(CodebergPagesOptions {
        repo: resolved.repo,
        owner: resolved.owner,
        canonical_domain: resolved.canonical_domain,
        site_output: resolved.site_output,
        token_secret: resolved.token_secret,
        source_branch: resolved.source_branch,
        deploy_app: resolved.deploy_app,
        extra_setup: cfg.ci.extra_setup.clone(),
    }))
}

fn resolve_codeberg_pages(
    cfg: &ProjectConfig,
    command: &InitCiCommand,
    inferred: Option<&CodebergPagesConfig>,
) -> Result<ResolvedCodebergPages> {
    let config = cfg.resolve_codeberg_pages()?;
    let repo = command
        .pages_repo
        .clone()
        .or_else(|| config.as_ref().map(|pages| pages.repo.clone()))
        .or_else(|| inferred.map(|pages| pages.repo.clone()))
        .context("--with-codeberg-pages requires --pages-repo or [ci.pages].repo")?;
    validate_download_repo("--pages-repo", &repo)?;
    let owner = repo
        .split_once('/')
        .expect("validated owner/repo")
        .0
        .to_owned();
    let token_secret = command
        .pages_token_secret
        .clone()
        .or_else(|| config.as_ref().map(|pages| pages.token_secret.clone()))
        .or_else(|| inferred.map(|pages| pages.token_secret.clone()))
        .unwrap_or_else(|| "codeberg_token".to_owned());
    let canonical_domain = command
        .pages_canonical_domain
        .clone()
        .or_else(|| {
            config
                .as_ref()
                .and_then(|pages| pages.canonical_domain.clone())
        })
        .or_else(|| inferred.and_then(|pages| pages.canonical_domain.clone()));
    let site_output = command
        .pages_site_output
        .clone()
        .or_else(|| config.as_ref().map(|pages| pages.site_output.clone()))
        .or_else(|| inferred.map(|pages| pages.site_output.clone()))
        .unwrap_or_else(|| ".#site".to_owned());
    let source_branch = command
        .pages_source_branch
        .clone()
        .or_else(|| config.as_ref().map(|pages| pages.source_branch.clone()))
        .or_else(|| inferred.map(|pages| pages.source_branch.clone()))
        .unwrap_or_else(|| "trunk".to_owned());
    let deploy_app = command
        .pages_deploy_app
        .clone()
        .or_else(|| config.as_ref().map(|pages| pages.deploy_app.clone()))
        .or_else(|| inferred.map(|pages| pages.deploy_app.clone()))
        .unwrap_or_else(|| ".#deploy-pages".to_owned());
    if token_secret.trim().is_empty() {
        bail!("--pages-token-secret must not be empty");
    }
    if canonical_domain
        .as_ref()
        .is_some_and(|domain| domain.trim().is_empty())
    {
        bail!("--pages-canonical-domain must not be empty");
    }
    if site_output.trim().is_empty() {
        bail!("--pages-site-output must not be empty");
    }
    if source_branch.trim().is_empty() {
        bail!("--pages-source-branch must not be empty");
    }
    if deploy_app.trim().is_empty() {
        bail!("--pages-deploy-app must not be empty");
    }

    Ok(ResolvedCodebergPages {
        repo,
        owner,
        canonical_domain,
        site_output,
        token_secret,
        source_branch,
        deploy_app,
    })
}

fn literal_runner_from_workflow(snapshot: &WorkflowSnapshot) -> Option<Vec<String>> {
    registry::literal_runner_labels(&snapshot.content)
}

fn pages_runner_from_snapshots(
    explicit_runner: Option<&str>,
    snapshots: &[WorkflowSnapshot],
    fallback: &ResolvedRunner,
) -> Result<ResolvedRunner> {
    if explicit_runner.is_some() {
        return Ok(fallback.clone());
    }
    if let Some(labels) = snapshots
        .iter()
        .find(|snapshot| workflow_name(&snapshot.relative_path) == Some("pages"))
        .and_then(literal_runner_from_workflow)
    {
        return ResolvedRunner::from_labels(labels);
    }
    Ok(fallback.clone())
}

fn infer_pages_from_workflows(
    workspace_root: &Path,
    platform: Platform,
    cfg: &ProjectConfig,
    snapshots: &[WorkflowSnapshot],
    pages_repo: Option<&str>,
) -> Result<Option<CodebergPagesConfig>> {
    if platform == Platform::Github {
        if cfg.ci.pages.is_some() {
            return Ok(None);
        }
        let Some(workflow) = snapshots
            .iter()
            .find(|snapshot| workflow_name(&snapshot.relative_path) == Some("pages"))
        else {
            return Ok(None);
        };
        let pages = registry::infer_github_pages_options(
            workspace_root,
            &workflow.relative_path,
            &workflow.content,
            pages_repo,
        )?;
        Ok(Some(codeberg_pages_config(Some(&pages))?))
    } else {
        infer_codeberg_pages_from_workflows(snapshots)
    }
}

fn infer_codeberg_pages_from_workflows(
    snapshots: &[WorkflowSnapshot],
) -> Result<Option<CodebergPagesConfig>> {
    let Some(workflow) = snapshots
        .iter()
        .find(|workflow| workflow_name(&workflow.relative_path) == Some("pages"))
    else {
        return Ok(None);
    };

    let Some(repo) = infer_pages_repo(&workflow.content) else {
        return Ok(None);
    };
    validate_download_repo("--pages-repo", &repo)?;
    Ok(Some(CodebergPagesConfig {
        repo,
        canonical_domain: infer_pages_canonical_domain(&workflow.content),
        site_output: infer_pages_site_output(&workflow.content)
            .unwrap_or_else(|| ".#site".to_owned()),
        token_secret: infer_pages_token_secret(&workflow.content)
            .unwrap_or_else(|| "codeberg_token".to_owned()),
        source_branch: infer_pages_source_branch(&workflow.content)
            .unwrap_or_else(|| "trunk".to_owned()),
        deploy_app: infer_pages_deploy_app(&workflow.content)
            .unwrap_or_else(|| ".#deploy-pages".to_owned()),
    }))
}

fn codeberg_pages_config(pages: Option<&CodebergPagesOptions>) -> Result<CodebergPagesConfig> {
    let pages = pages.context("--with-codeberg-pages did not resolve a Pages configuration")?;
    Ok(CodebergPagesConfig {
        repo: pages.repo.clone(),
        canonical_domain: pages.canonical_domain.clone(),
        site_output: pages.site_output.clone(),
        token_secret: pages.token_secret.clone(),
        source_branch: pages.source_branch.clone(),
        deploy_app: pages.deploy_app.clone(),
    })
}

fn vscode_options(cfg: &ProjectConfig) -> Result<ResolvedVscode> {
    cfg.resolve_vscode()?
        .context("--with-vscode requires a [vscode] section")
}

fn vscode_runner(
    platform: Platform,
    vscode: &ResolvedVscode,
    fallback: &ResolvedRunner,
) -> Result<ResolvedRunner> {
    if let Some(runner) = &vscode.runner {
        return ResolvedRunner::literal(runner)
            .map_err(|err| anyhow::anyhow!("invalid [vscode].runner: {err}"));
    }
    Ok(editor_runner_fallback(platform, fallback))
}

fn jetbrains_options(cfg: &ProjectConfig) -> Result<ResolvedJetbrains> {
    cfg.resolve_jetbrains()?
        .context("--with-jetbrains requires a [jetbrains] section with plugin_xml_id")
}

fn jetbrains_runner(
    platform: Platform,
    jetbrains: &ResolvedJetbrains,
    fallback: &ResolvedRunner,
) -> Result<ResolvedRunner> {
    if let Some(runner) = &jetbrains.runner {
        return ResolvedRunner::literal(runner)
            .map_err(|err| anyhow::anyhow!("invalid [jetbrains].runner: {err}"));
    }
    Ok(editor_runner_fallback(platform, fallback))
}

/// Editor publishers default to a GitHub-hosted runner on GitHub; on Forgejo
/// they keep the release runner, which is the project's self-hosted pool.
fn editor_runner_fallback(platform: Platform, fallback: &ResolvedRunner) -> ResolvedRunner {
    if platform == Platform::Github {
        return ResolvedRunner {
            name: None,
            labels: vec!["ubuntu-24.04".to_owned()],
        };
    }
    fallback.clone()
}

fn chocolatey_options(
    cfg: &ProjectConfig,
    args: &ChocolateyOverridesArgs,
    package: &cargo::Package,
) -> Result<ChocolateyOptions> {
    let resolved = cfg.resolve_chocolatey(args.as_overrides(), package)?;
    validate_download_repo("--choco-download-repo", &resolved.download_repo)?;
    Ok(chocolatey_options_from_resolved(resolved))
}

fn chocolatey_options_from_resolved(resolved: ResolvedChocolatey) -> ChocolateyOptions {
    ChocolateyOptions {
        name: resolved.name,
        id: resolved.id,
        title: resolved.title,
        authors: resolved.authors,
        description: resolved.description,
        summary: resolved.summary,
        project_url: resolved.project_url,
        license_url: resolved.license_url,
        icon_url: resolved.icon_url,
        package_source_url: resolved.package_source_url,
        docs_url: resolved.docs_url,
        bug_tracker_url: resolved.bug_tracker_url,
        project_source_url: resolved.project_source_url,
        tags: resolved.tags,
        release_notes_url: resolved.release_notes_url,
        download_repo: resolved.download_repo,
        archive_pattern: resolved.archive_pattern,
        push_source: resolved.push.source,
    }
}

fn scoop_options(
    cfg: &ProjectConfig,
    args: &ScoopOverridesArgs,
    package: &cargo::Package,
) -> Result<ScoopOptions> {
    let resolved = cfg.resolve_scoop(args.as_overrides(), package)?;
    validate_download_repo("--scoop-download-repo", &resolved.download_repo)?;
    Ok(scoop_options_from_resolved(resolved))
}

fn scoop_options_from_resolved(resolved: ResolvedScoop) -> ScoopOptions {
    ScoopOptions {
        name: resolved.name,
        bucket_url: resolved.bucket_url,
        bucket_token_secret: resolved.bucket_token_secret,
        description: resolved.description,
        homepage: resolved.homepage,
        license: resolved.license,
        download_repo: resolved.download_repo,
        archive_pattern: resolved.archive_pattern,
        binaries: resolved.binaries,
        x64: resolved.architectures.x64,
        arm64: resolved.architectures.arm64,
    }
}

fn homebrew_options(
    cfg: &ProjectConfig,
    args: &HomebrewOverridesArgs,
    package: &cargo::Package,
) -> Result<HomebrewOptions> {
    let resolved = cfg.resolve_homebrew(args.as_overrides(), package)?;
    let tap_url = normalize_tap_url(&resolved.tap_url)?;
    validate_download_repo("--homebrew-download-repo", &resolved.download_repo)?;
    let platforms = homebrew_platforms(&resolved);
    Ok(HomebrewOptions {
        name: resolved.name,
        binaries: resolved.binaries,
        tap_url,
        tap_token_secret: resolved.tap_token_secret,
        description: resolved.description,
        homepage: resolved.homepage,
        license: resolved.license,
        archive_pattern: resolved.archive_pattern,
        download_repo: resolved.download_repo,
        platforms,
    })
}

fn normalize_tap_url(value: &str) -> Result<String> {
    if value.is_empty() {
        bail!("--homebrew-tap cannot be empty");
    }
    let with_scheme = if value.starts_with("https://") || value.starts_with("http://") {
        value.to_owned()
    } else {
        format!("https://{value}")
    };
    let (_, path) = with_scheme
        .trim_start_matches("https://")
        .trim_start_matches("http://")
        .split_once('/')
        .ok_or_else(|| anyhow::anyhow!("--homebrew-tap must include a repository path"))?;
    if path.trim_matches('/').is_empty() {
        bail!("--homebrew-tap must include a repository path");
    }
    if with_scheme
        .rsplit_once('.')
        .is_some_and(|(_, ext)| ext == "git")
    {
        Ok(with_scheme)
    } else {
        Ok(format!("{with_scheme}.git"))
    }
}

fn homebrew_platforms(resolved: &ResolvedHomebrew) -> HomebrewPlatformSet {
    HomebrewPlatformSet {
        darwin_arm: resolved.platforms.darwin_arm,
        darwin_intel: resolved.platforms.darwin_intel,
        linux_arm: resolved.platforms.linux_arm,
        linux_intel: resolved.platforms.linux_intel,
    }
}

pub(crate) fn validate_runner(value: Option<&str>) -> Result<()> {
    value.map(validate_runner_label).transpose()?;
    Ok(())
}

pub(crate) fn apply_granular_step_runners(
    step_runners: &mut BTreeMap<String, String>,
    runtime: Runtime,
) {
    if runtime == Runtime::Nix {
        step_runners
            .entry(ci::STEP_FLAKE_CHECK.to_string())
            .or_insert_with(|| "atlas-nix-trusted".to_string());
    }
    step_runners
        .entry(
            if runtime == Runtime::Nix && !step_runners.contains_key(ci::STEP_CARGO_FMT) {
                ci::STEP_FORMAT.to_string()
            } else {
                ci::STEP_CARGO_FMT.to_string()
            },
        )
        .or_insert_with(|| "codeberg-tiny".to_string());
    step_runners
        .entry(ci::STEP_CARGO_CLIPPY.to_string())
        .or_insert_with(|| "codeberg-small".to_string());
    step_runners
        .entry(ci::STEP_CARGO_TEST.to_string())
        .or_insert_with(|| "codeberg-medium".to_string());
    step_runners
        .entry(ci::STEP_CARGO_DOC.to_string())
        .or_insert_with(|| "codeberg-small".to_string());
    step_runners
        .entry(ci::STEP_CARGO_PACKAGE.to_string())
        .or_insert_with(|| "codeberg-medium".to_string());
    step_runners
        .entry(ci::STEP_QUALITY_TOOLS.to_string())
        .or_insert_with(|| "codeberg-small".to_string());
}
