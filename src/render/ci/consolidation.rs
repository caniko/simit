//! Phase 2 gate-equivalence prover and single-pod workspace fan-out
//! consolidation for `[ci].runner_profile = "canix-k8s-v1"` with
//! `[ci].k8s_consolidation = "consolidated"`.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::PathBuf;

use anyhow::{Result, bail, ensure};
use serde::{Deserialize, Serialize};

use super::k8s_profile::{
    K8sProfileContext, cpu_runs_on_expr, env_references_secrets, hosted_ubuntu_fallback,
    is_hosted_only_extra_setup, is_kvm_installable, is_legacy_docker_command, is_oci_installable,
    kvm_runs_on_expr, partition_hosted_cargo_jobs_clamp, push_hosted_cargo_jobs_clamp_step,
    push_k8s_checkout_step, push_k8s_concurrency, push_k8s_kvm_steps, push_k8s_nix_setup_steps,
    push_quarantined_nar_output_step, text_references_secrets,
    validate_qualification_workflow_security,
};
use super::{
    CHECKOUT_COMPAT_VERSION, CHECKOUT_VERSION, CiComponent, CiOptions, NIX_FORMAT_COMMAND,
    OmCiMode, SelfCheckOptions, StepCondition, clippy_targets, command_prefix, docs_command_prefix,
    feature_args, github_action_version, msrv_check_command, needs_no_default_pass,
    project_check_command, push_ci_branches, push_docs_gate_job, push_docs_gate_keys,
    push_extra_setup_steps, push_generated_workflow_header, push_github_read_permissions,
    push_install_nix_step_with_cache, push_job_env, push_nix_cargo_bin_path_step,
    push_nix_cargo_cache_steps, push_om_ci_step, push_quality_ci_steps, push_required_env_step,
    push_required_gate_jobs, push_required_secrets_header, push_sccache_stats_step,
    push_self_check_steps, runs_on, shell_word, trim_trailing_blank_lines, unit_test_target_args,
};
use crate::cargo::Package;
use crate::cli::{Platform, Runtime, WorkspaceStrategy};
use crate::config::{NixBuildConfig, RunnerProfile};
use crate::project::GeneratedFile;
use crate::user_config::ResolvedCiRunners;

/// Feature-activation mode for a qualification gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DefaultFeaturesMode {
    Default,
    NoDefaultFeatures,
    AllFeatures,
    NotApplicable,
}

/// Kind of verification command owned by a qualification gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum GateCommandKind {
    Format,
    Audit,
    Deny,
    FlakeWiring,
    FlakeCheck,
    OmCi,
    ProjectCheck,
    CargoTest,
    CargoNextest,
    CargoDoctest,
    CargoClippy,
    CargoDoc,
    CargoMsrv,
    CargoPackage,
    SelfCheck,
    RequiredGate,
    NixBuild,
    NixOciInspect,
}

/// Execution capability required by a qualification gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum GateCapability {
    LinuxX86_64Cpu,
    LinuxX86_64Kvm,
    LinuxAarch64,
    DarwinAarch64,
    WindowsX86_64,
    DaemonlessOci,
    HostedDocker,
}

/// GitHub Actions trigger event covered by a qualification gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TriggerEvent {
    Push,
    PullRequest,
    WorkflowDispatch,
}

/// Formal gate identity key compared before and after consolidation.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct GateKey {
    pub package: Option<String>,
    pub features: BTreeSet<String>,
    pub default_features_mode: DefaultFeaturesMode,
    pub target: String,
    pub toolchain: String,
    pub command_kind: GateCommandKind,
    pub include_tests: bool,
    pub nix_installable: Option<String>,
    pub required_capabilities: BTreeSet<GateCapability>,
    pub trigger_event: TriggerEvent,
}

/// Complete formal inventory of qualification gates before or after
/// consolidation.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GateInventory {
    pub gates: BTreeSet<GateKey>,
}

/// Structural diff surfaced when post-consolidation gates diverge from
/// pre-consolidation gates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GateEquivalenceDiff {
    pub missing_after: BTreeSet<GateKey>,
    pub unexpected_after: BTreeSet<GateKey>,
}

impl std::fmt::Display for GateEquivalenceDiff {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        writeln!(f, "gate-equivalence proof failed:")?;
        for gate in &self.missing_after {
            writeln!(
                f,
                "  MISSING: pkg={:?} kind={:?} mode={:?} features={:?} target={} toolchain={} tests={} nix={:?} caps={:?} trigger={:?}",
                gate.package,
                gate.command_kind,
                gate.default_features_mode,
                gate.features,
                gate.target,
                gate.toolchain,
                gate.include_tests,
                gate.nix_installable,
                gate.required_capabilities,
                gate.trigger_event,
            )?;
        }
        for gate in &self.unexpected_after {
            writeln!(
                f,
                "  UNEXPECTED: pkg={:?} kind={:?} mode={:?} features={:?} target={} toolchain={} tests={} nix={:?} caps={:?} trigger={:?}",
                gate.package,
                gate.command_kind,
                gate.default_features_mode,
                gate.features,
                gate.target,
                gate.toolchain,
                gate.include_tests,
                gate.nix_installable,
                gate.required_capabilities,
                gate.trigger_event,
            )?;
        }
        Ok(())
    }
}

impl std::error::Error for GateEquivalenceDiff {}

impl GateInventory {
    pub fn insert(&mut self, key: GateKey) {
        self.gates.insert(key);
    }

    pub fn len(&self) -> usize {
        self.gates.len()
    }

    pub fn is_empty(&self) -> bool {
        self.gates.is_empty()
    }

    /// Prove exact gate set equivalence (`before == after`).
    pub fn verify_equivalent(&self, after: &Self) -> std::result::Result<(), GateEquivalenceDiff> {
        let missing_after: BTreeSet<_> = self.gates.difference(&after.gates).cloned().collect();
        let unexpected_after: BTreeSet<_> = after.gates.difference(&self.gates).cloned().collect();
        if missing_after.is_empty() && unexpected_after.is_empty() {
            Ok(())
        } else {
            Err(GateEquivalenceDiff {
                missing_after,
                unexpected_after,
            })
        }
    }
}

/// Whether a multi-crate workspace can safely collapse into `--workspace`
/// commands without changing Cargo feature activation or dropping per-crate
/// gates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkspaceAggregateDecision {
    /// Cargo feature graph proves identical feature activation across every
    /// member; `--workspace` is semantically equivalent.
    WorkspaceAggregate,
    /// Distinct features, `--no-default-features`, MSRV, doctests, exclusions,
    /// targets, or per-crate `cargo package` gates require sequential `-p`
    /// commands inside the single warm pod.
    SequentialPackages { reasons: Vec<String> },
}

fn clean_utf8_path(path: &camino::Utf8Path) -> camino::Utf8PathBuf {
    use camino::Utf8Component;
    let mut parts: Vec<Utf8Component<'_>> = Vec::new();
    for component in path.components() {
        match component {
            Utf8Component::CurDir => {}
            Utf8Component::ParentDir => match parts.last() {
                Some(Utf8Component::Normal(_)) => {
                    parts.pop();
                }
                Some(Utf8Component::RootDir) => {}
                _ => parts.push(component),
            },
            _ => parts.push(component),
        }
    }
    let mut cleaned = camino::Utf8PathBuf::new();
    for part in parts {
        cleaned.push(part.as_str());
    }
    cleaned
}

/// Prove whether `--workspace` produces identical Cargo feature activation and
/// gate coverage as per-member `-p` execution.
pub fn analyze_workspace_aggregate_eligibility(
    packages: &[Package],
    options: &CiOptions,
) -> WorkspaceAggregateDecision {
    let mut reasons = Vec::new();
    if options.check_command.is_some() {
        return WorkspaceAggregateDecision::WorkspaceAggregate;
    }
    if options.partial_workspace_selection {
        reasons.push(
            "selected packages are a strict subset of workspace members; `--workspace` would expand to unselected crates"
                .to_owned(),
        );
    }
    if !options.exclude_packages.is_empty() {
        reasons.push("workspace uses [ci].exclude_packages".to_owned());
    }
    if !options.package_features.is_empty() {
        reasons.push("workspace declares per-package [ci.package_features]".to_owned());
    }
    if options.with_msrv {
        reasons.push("workspace enables MSRV verification per crate".to_owned());
    }
    let mut member_opts = options.clone();
    member_opts.workspace_strategy = WorkspaceStrategy::Members;
    let mut any_needs_no_default = false;
    let mut any_doctests = false;
    let mut any_publishable = false;
    for pkg in packages {
        if needs_no_default_pass(pkg, &member_opts) {
            any_needs_no_default = true;
        }
        if pkg.has_doctests() {
            any_doctests = true;
        }
        if pkg.is_publishable() {
            any_publishable = true;
        }
    }
    if any_needs_no_default {
        reasons.push(
            "one or more packages require isolated -p --no-default-features verification"
                .to_owned(),
        );
    }
    if options.with_nextest && !options.unit_tests_only && any_doctests {
        reasons.push(
            "workspace enables nextest with crate doctests requiring per-package doctest verification"
                .to_owned(),
        );
    }
    if any_publishable && options.workspace_strategy != WorkspaceStrategy::Aggregate {
        reasons
            .push("publishable packages require per-package `cargo package -p` gates".to_owned());
    }

    if packages.len() > 1 {
        type NormalizedDep = (
            String,
            Option<String>,
            Option<camino::Utf8PathBuf>,
            Option<String>,
            Option<String>,
            bool,
            Vec<String>,
        );
        let workspace_member_dirs: BTreeSet<(String, camino::Utf8PathBuf)> = packages
            .iter()
            .filter_map(|pkg| {
                pkg.manifest_path
                    .parent()
                    .map(|dir| (pkg.name.clone(), clean_utf8_path(dir)))
            })
            .collect();
        let mut any_optional_features = false;
        let mut any_dep_feature_edge = false;
        let mut external_dep_sets: Vec<BTreeSet<NormalizedDep>> =
            Vec::with_capacity(packages.len());
        let first_lib = packages.first().is_some_and(Package::has_library_target);
        let first_bin = packages.first().is_some_and(Package::has_binary_target);
        let mut mixed_target_kinds = false;

        for pkg in packages {
            if pkg.has_any_feature() {
                any_optional_features = true;
            }
            let pkg_dir = pkg.manifest_path.parent().map(clean_utf8_path);
            let mut pkg_ext_deps = BTreeSet::new();
            for dep in &pkg.dependencies {
                if dep.optional || !dep.uses_default_features || dep.target.is_some() {
                    any_dep_feature_edge = true;
                }
                let mut sorted_feats = dep.features.clone();
                sorted_feats.sort();
                sorted_feats.dedup();
                if let Some(dep_path) = &dep.path {
                    let resolved_path = if dep_path.is_absolute() {
                        clean_utf8_path(dep_path)
                    } else if let Some(dir) = &pkg_dir {
                        clean_utf8_path(&dir.join(dep_path))
                    } else {
                        clean_utf8_path(dep_path)
                    };
                    if workspace_member_dirs.contains(&(dep.name.clone(), resolved_path.clone())) {
                        if !sorted_feats.is_empty() {
                            any_dep_feature_edge = true;
                        }
                    } else {
                        pkg_ext_deps.insert((
                            dep.name.clone(),
                            dep.source.clone(),
                            Some(resolved_path),
                            dep.req.clone(),
                            dep.kind.clone(),
                            dep.uses_default_features,
                            sorted_feats,
                        ));
                    }
                } else {
                    pkg_ext_deps.insert((
                        dep.name.clone(),
                        dep.source.clone(),
                        None,
                        dep.req.clone(),
                        dep.kind.clone(),
                        dep.uses_default_features,
                        sorted_feats,
                    ));
                }
            }
            external_dep_sets.push(pkg_ext_deps);
            if pkg.has_library_target() != first_lib || pkg.has_binary_target() != first_bin {
                mixed_target_kinds = true;
            }
        }

        // With `--no-deps` metadata, disjoint external or non-workspace path
        // dependencies can pull in different transitive features that unify
        // under `--workspace`. Require identical normalized dependency sets
        // across all members.
        let any_divergent_external_deps = external_dep_sets
            .first()
            .is_some_and(|first| external_dep_sets.iter().skip(1).any(|set| set != first));

        if any_optional_features {
            reasons.push(
                "workspace members declare optional features whose activation can unify differently under --workspace"
                    .to_owned(),
            );
        }
        if any_dep_feature_edge || any_divergent_external_deps {
            reasons.push(
                "workspace members have optional, no-default-features, target-conditional, or non-identical external or non-workspace path dependency graphs that can unify transitive features under --workspace"
                    .to_owned(),
            );
        }
        if mixed_target_kinds {
            reasons.push(
                "workspace members mix library and binary target shapes affecting clippy/test target selection"
                    .to_owned(),
            );
        }
    }
    if reasons.is_empty() {
        WorkspaceAggregateDecision::WorkspaceAggregate
    } else {
        WorkspaceAggregateDecision::SequentialPackages { reasons }
    }
}

/// One concrete shell command bound to one or more formal [`GateKey`] entries
/// executed inside the single consolidated Rust pod.
#[derive(Debug, Clone)]
pub struct RecordedGateStep {
    pub gate_id: String,
    pub display_name: String,
    pub command: String,
    pub keys: Vec<GateKey>,
}

/// Validated consolidated execution plan for Rust CI.
#[derive(Debug, Clone)]
pub struct ConsolidatedRustPlan {
    pub decision: WorkspaceAggregateDecision,
    pub before_inventory: GateInventory,
    pub after_inventory: GateInventory,
    pub recorded_steps: Vec<RecordedGateStep>,
}

fn default_rust_triggers() -> &'static [TriggerEvent] {
    &[TriggerEvent::Push, TriggerEvent::PullRequest]
}

fn nix_build_triggers() -> &'static [TriggerEvent] {
    &[
        TriggerEvent::Push,
        TriggerEvent::PullRequest,
        TriggerEvent::WorkflowDispatch,
    ]
}

fn cpu_caps() -> BTreeSet<GateCapability> {
    BTreeSet::from([GateCapability::LinuxX86_64Cpu])
}

fn capabilities_for_nix_installable(
    installable: &str,
    nix_build: &NixBuildConfig,
    any_classified_kvm: bool,
) -> BTreeSet<GateCapability> {
    let mut caps = BTreeSet::new();
    let system = resolve_installable_system(installable, nix_build);
    match system.as_deref() {
        Some("aarch64-linux") => {
            caps.insert(GateCapability::LinuxAarch64);
        }
        Some("aarch64-darwin" | "x86_64-darwin") => {
            caps.insert(GateCapability::DarwinAarch64);
        }
        Some(sys) if sys.contains("windows") => {
            caps.insert(GateCapability::WindowsX86_64);
        }
        _ => {
            if is_kvm_installable(installable, &nix_build.kvm_installables)
                || (nix_build.kvm && !any_classified_kvm)
            {
                caps.insert(GateCapability::LinuxX86_64Kvm);
            } else {
                caps.insert(GateCapability::LinuxX86_64Cpu);
            }
        }
    }
    if is_oci_installable(installable, &nix_build.oci_installables) {
        caps.insert(GateCapability::DaemonlessOci);
    }
    caps
}

/// Extract the Nix system from a system-qualified installable such as
/// `.#checks.x86_64-linux.test` or `.#packages.aarch64-darwin.default`.
pub fn infer_installable_system(installable: &str) -> Option<String> {
    let (_, attr) = installable.split_once('#')?;
    let attr = attr.split_once('^').map_or(attr, |(path, _)| path);
    let mut parts = attr.splitn(3, '.');
    let root = parts.next()?;
    let system = parts.next()?;
    let name = parts.next();
    let valid_output = match root {
        "checks" | "packages" | "legacyPackages" | "devShells" | "apps" | "nixosTests"
        | "hydraJobs" | "ociImages" | "dockerImages" => name.is_some_and(|n| !n.is_empty()),
        "formatter" | "defaultPackage" | "devShell" => name.is_none(),
        _ => false,
    };
    if valid_output
        && matches!(
            system,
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
    {
        return Some(system.to_owned());
    }
    None
}

pub(super) fn resolve_installable_system(
    installable: &str,
    nix_build: &NixBuildConfig,
) -> Option<String> {
    if !nix_build.system_runners.is_empty()
        && let Ok(system) = nix_build.installable_system(installable)
    {
        return Some(system.to_owned());
    }
    infer_installable_system(installable)
}

fn effective_package_features(package: &Package, options: &CiOptions) -> BTreeSet<String> {
    if options.all_features {
        package.features.keys().cloned().collect()
    } else if let Some(explicit) = options.package_features.get(&package.name) {
        explicit.iter().cloned().collect()
    } else if package.has_non_empty_default_feature() {
        BTreeSet::from(["default".to_owned()])
    } else {
        BTreeSet::new()
    }
}

fn primary_feature_mode(options: &CiOptions) -> DefaultFeaturesMode {
    if options.all_features {
        DefaultFeaturesMode::AllFeatures
    } else {
        DefaultFeaturesMode::Default
    }
}

fn package_target_label(package: &Package, options: &CiOptions) -> String {
    let args = unit_test_target_args(package, options).trim();
    if args.is_empty() {
        "default".to_owned()
    } else {
        args.to_owned()
    }
}

fn package_clippy_target_label(package: &Package, options: &CiOptions) -> String {
    clippy_targets(package, options).trim().to_owned()
}

fn append_rust_repo_gates(
    inventory: &mut GateInventory,
    options: &CiOptions,
    self_check_enabled: bool,
) {
    for &trigger_event in default_rust_triggers() {
        if options.check_command.is_none() {
            inventory.insert(GateKey {
                package: None,
                features: BTreeSet::new(),
                default_features_mode: DefaultFeaturesMode::NotApplicable,
                target: "workspace".to_owned(),
                toolchain: "nix-devshell".to_owned(),
                command_kind: GateCommandKind::Format,
                include_tests: false,
                nix_installable: None,
                required_capabilities: cpu_caps(),
                trigger_event,
            });
            if options.with_audit {
                inventory.insert(GateKey {
                    package: None,
                    features: BTreeSet::new(),
                    default_features_mode: DefaultFeaturesMode::NotApplicable,
                    target: "workspace".to_owned(),
                    toolchain: "nix-devshell".to_owned(),
                    command_kind: GateCommandKind::Audit,
                    include_tests: false,
                    nix_installable: None,
                    required_capabilities: cpu_caps(),
                    trigger_event,
                });
            }
            if options.with_deny {
                inventory.insert(GateKey {
                    package: None,
                    features: BTreeSet::new(),
                    default_features_mode: DefaultFeaturesMode::NotApplicable,
                    target: "workspace".to_owned(),
                    toolchain: "nix-devshell".to_owned(),
                    command_kind: GateCommandKind::Deny,
                    include_tests: false,
                    nix_installable: None,
                    required_capabilities: cpu_caps(),
                    trigger_event,
                });
            }
        }
        if options.components.contains(&CiComponent::FlakeWiring) {
            inventory.insert(GateKey {
                package: None,
                features: BTreeSet::new(),
                default_features_mode: DefaultFeaturesMode::NotApplicable,
                target: "flake".to_owned(),
                toolchain: "nix".to_owned(),
                command_kind: GateCommandKind::FlakeWiring,
                include_tests: false,
                nix_installable: None,
                required_capabilities: cpu_caps(),
                trigger_event,
            });
        }
        if options.independent_lanes {
            if super::independent_lanes::evaluation_enabled(Runtime::Nix, options) {
                inventory.insert(GateKey {
                    package: None,
                    features: BTreeSet::new(),
                    default_features_mode: DefaultFeaturesMode::NotApplicable,
                    target: "flake".to_owned(),
                    toolchain: "nix".to_owned(),
                    command_kind: GateCommandKind::FlakeCheck,
                    include_tests: false,
                    nix_installable: None,
                    required_capabilities: cpu_caps(),
                    trigger_event,
                });
            }
            if super::independent_lanes::realization_enabled(options) {
                inventory.insert(GateKey {
                    package: None,
                    features: BTreeSet::new(),
                    default_features_mode: DefaultFeaturesMode::NotApplicable,
                    target: "flake".to_owned(),
                    toolchain: "nix".to_owned(),
                    command_kind: GateCommandKind::FlakeCheck,
                    include_tests: true,
                    nix_installable: None,
                    required_capabilities: cpu_caps(),
                    trigger_event,
                });
            }
        } else if options.om_ci != OmCiMode::Replace
            && let Some(command) = options.flake_check_command()
        {
            inventory.insert(GateKey {
                package: None,
                features: BTreeSet::new(),
                default_features_mode: DefaultFeaturesMode::NotApplicable,
                target: "flake".to_owned(),
                toolchain: "nix".to_owned(),
                command_kind: GateCommandKind::FlakeCheck,
                include_tests: command == "nix flake check",
                nix_installable: None,
                required_capabilities: cpu_caps(),
                trigger_event,
            });
        }
        if options.om_ci != OmCiMode::Off {
            inventory.insert(GateKey {
                package: None,
                features: BTreeSet::new(),
                default_features_mode: DefaultFeaturesMode::NotApplicable,
                target: "flake".to_owned(),
                toolchain: "omnix".to_owned(),
                command_kind: GateCommandKind::OmCi,
                include_tests: true,
                nix_installable: None,
                required_capabilities: cpu_caps(),
                trigger_event,
            });
        }
        if options.check_command.is_some() {
            inventory.insert(GateKey {
                package: None,
                features: BTreeSet::new(),
                default_features_mode: DefaultFeaturesMode::NotApplicable,
                target: "workspace".to_owned(),
                toolchain: "nix-devshell".to_owned(),
                command_kind: GateCommandKind::ProjectCheck,
                include_tests: true,
                nix_installable: None,
                required_capabilities: cpu_caps(),
                trigger_event,
            });
        }
        if self_check_enabled {
            inventory.insert(GateKey {
                package: None,
                features: BTreeSet::new(),
                default_features_mode: DefaultFeaturesMode::NotApplicable,
                target: "workspace".to_owned(),
                toolchain: "nix-devshell".to_owned(),
                command_kind: GateCommandKind::SelfCheck,
                include_tests: false,
                nix_installable: None,
                required_capabilities: cpu_caps(),
                trigger_event,
            });
        }
        for gate in &options.required_gates {
            let mut caps = BTreeSet::new();
            if is_legacy_docker_command(&gate.run) {
                caps.insert(GateCapability::HostedDocker);
            } else {
                caps.insert(GateCapability::LinuxX86_64Cpu);
            }
            inventory.insert(GateKey {
                package: None,
                features: BTreeSet::new(),
                default_features_mode: DefaultFeaturesMode::NotApplicable,
                target: format!("gate:{}", gate.id),
                toolchain: gate
                    .runtime
                    .map_or("nix-devshell", crate::config::GateRuntime::as_str)
                    .to_owned(),
                command_kind: GateCommandKind::RequiredGate,
                include_tests: true,
                nix_installable: None,
                required_capabilities: caps,
                trigger_event,
            });
        }
    }
}

fn member_gate_keys_for_package(
    package: &Package,
    options: &CiOptions,
    include_cargo_package: bool,
) -> Vec<GateKey> {
    if options.check_command.is_some() || options.om_ci == OmCiMode::Replace {
        let mut keys = Vec::new();
        if options.om_ci == OmCiMode::Replace && options.check_command.is_none() {
            for &trigger_event in default_rust_triggers() {
                if options.with_msrv
                    && let Some(msrv) = &package.rust_version
                {
                    keys.push(GateKey {
                        package: Some(package.name.clone()),
                        features: effective_package_features(package, options),
                        default_features_mode: primary_feature_mode(options),
                        target: "--all-targets".to_owned(),
                        toolchain: format!("msrv-{msrv}"),
                        command_kind: GateCommandKind::CargoMsrv,
                        include_tests: false,
                        nix_installable: None,
                        required_capabilities: cpu_caps(),
                        trigger_event,
                    });
                }
                if options.with_docs {
                    keys.push(GateKey {
                        package: Some(package.name.clone()),
                        features: package.features.keys().cloned().collect(),
                        default_features_mode: DefaultFeaturesMode::AllFeatures,
                        target: "doc".to_owned(),
                        toolchain: "nix-docs".to_owned(),
                        command_kind: GateCommandKind::CargoDoc,
                        include_tests: false,
                        nix_installable: None,
                        required_capabilities: cpu_caps(),
                        trigger_event,
                    });
                }
            }
        }
        return keys;
    }

    let mut member_opts = options.clone();
    member_opts.workspace_strategy = WorkspaceStrategy::Members;
    let no_default = needs_no_default_pass(package, &member_opts);
    let test_kind = if options.with_nextest {
        GateCommandKind::CargoNextest
    } else {
        GateCommandKind::CargoTest
    };
    let test_target = package_target_label(package, &member_opts);
    let clippy_target = package_clippy_target_label(package, &member_opts);
    let primary_features = effective_package_features(package, options);
    let primary_mode = primary_feature_mode(options);

    let mut keys = Vec::new();
    for &trigger_event in default_rust_triggers() {
        keys.push(GateKey {
            package: Some(package.name.clone()),
            features: primary_features.clone(),
            default_features_mode: primary_mode,
            target: test_target.clone(),
            toolchain: "nix-devshell".to_owned(),
            command_kind: test_kind,
            include_tests: true,
            nix_installable: None,
            required_capabilities: cpu_caps(),
            trigger_event,
        });
        if no_default {
            keys.push(GateKey {
                package: Some(package.name.clone()),
                features: BTreeSet::new(),
                default_features_mode: DefaultFeaturesMode::NoDefaultFeatures,
                target: test_target.clone(),
                toolchain: "nix-devshell".to_owned(),
                command_kind: test_kind,
                include_tests: true,
                nix_installable: None,
                required_capabilities: cpu_caps(),
                trigger_event,
            });
        }
        if options.with_nextest && !options.unit_tests_only && package.has_doctests() {
            keys.push(GateKey {
                package: Some(package.name.clone()),
                features: primary_features.clone(),
                default_features_mode: primary_mode,
                target: "--doc".to_owned(),
                toolchain: "nix-devshell".to_owned(),
                command_kind: GateCommandKind::CargoDoctest,
                include_tests: true,
                nix_installable: None,
                required_capabilities: cpu_caps(),
                trigger_event,
            });
            if no_default {
                keys.push(GateKey {
                    package: Some(package.name.clone()),
                    features: BTreeSet::new(),
                    default_features_mode: DefaultFeaturesMode::NoDefaultFeatures,
                    target: "--doc".to_owned(),
                    toolchain: "nix-devshell".to_owned(),
                    command_kind: GateCommandKind::CargoDoctest,
                    include_tests: true,
                    nix_installable: None,
                    required_capabilities: cpu_caps(),
                    trigger_event,
                });
            }
        }
        if options.with_msrv
            && let Some(msrv) = &package.rust_version
        {
            keys.push(GateKey {
                package: Some(package.name.clone()),
                features: primary_features.clone(),
                default_features_mode: primary_mode,
                target: "--all-targets".to_owned(),
                toolchain: format!("msrv-{msrv}"),
                command_kind: GateCommandKind::CargoMsrv,
                include_tests: false,
                nix_installable: None,
                required_capabilities: cpu_caps(),
                trigger_event,
            });
        }
        if options.with_docs {
            keys.push(GateKey {
                package: Some(package.name.clone()),
                features: package.features.keys().cloned().collect(),
                default_features_mode: DefaultFeaturesMode::AllFeatures,
                target: "doc".to_owned(),
                toolchain: "nix-docs".to_owned(),
                command_kind: GateCommandKind::CargoDoc,
                include_tests: false,
                nix_installable: None,
                required_capabilities: cpu_caps(),
                trigger_event,
            });
        }
        keys.push(GateKey {
            package: Some(package.name.clone()),
            features: primary_features.clone(),
            default_features_mode: primary_mode,
            target: clippy_target.clone(),
            toolchain: "nix-devshell".to_owned(),
            command_kind: GateCommandKind::CargoClippy,
            include_tests: options.clippy_all_targets,
            nix_installable: None,
            required_capabilities: cpu_caps(),
            trigger_event,
        });
        if no_default {
            keys.push(GateKey {
                package: Some(package.name.clone()),
                features: BTreeSet::new(),
                default_features_mode: DefaultFeaturesMode::NoDefaultFeatures,
                target: clippy_target.clone(),
                toolchain: "nix-devshell".to_owned(),
                command_kind: GateCommandKind::CargoClippy,
                include_tests: options.clippy_all_targets,
                nix_installable: None,
                required_capabilities: cpu_caps(),
                trigger_event,
            });
        }
        if include_cargo_package && package.is_publishable() {
            keys.push(GateKey {
                package: Some(package.name.clone()),
                features: BTreeSet::new(),
                default_features_mode: DefaultFeaturesMode::NotApplicable,
                target: "package".to_owned(),
                toolchain: "nix-devshell".to_owned(),
                command_kind: GateCommandKind::CargoPackage,
                include_tests: false,
                nix_installable: None,
                required_capabilities: cpu_caps(),
                trigger_event,
            });
        }
    }
    keys
}

/// Compute the complete pre-consolidation [`GateInventory`] for Rust packages
/// and optional Nix build installables.
pub fn compute_unconsolidated_inventory(
    packages: &[Package],
    options: &CiOptions,
    self_check_enabled: bool,
    nix_builds: &[String],
    nix_build_config: &NixBuildConfig,
) -> GateInventory {
    let mut inventory = GateInventory::default();
    let include_cargo_package = options.workspace_strategy != WorkspaceStrategy::Aggregate;
    if !packages.is_empty() {
        append_rust_repo_gates(&mut inventory, options, self_check_enabled);
        for package in packages {
            if options.exclude_packages.contains(&package.name) {
                continue;
            }
            for key in member_gate_keys_for_package(package, options, include_cargo_package) {
                inventory.insert(key);
            }
        }
    }
    append_nix_installable_gates(&mut inventory, nix_builds, nix_build_config);
    inventory
}

/// Append formal Nix installable (and daemonless OCI inspection) gate keys to
/// an inventory.
pub fn append_nix_installable_gates(
    inventory: &mut GateInventory,
    nix_builds: &[String],
    nix_build_config: &NixBuildConfig,
) {
    let any_classified_kvm = nix_builds
        .iter()
        .any(|inst| is_kvm_installable(inst, &nix_build_config.kvm_installables));
    for installable in nix_builds {
        let caps =
            capabilities_for_nix_installable(installable, nix_build_config, any_classified_kvm);
        let target = resolve_installable_system(installable, nix_build_config)
            .unwrap_or_else(|| "x86_64-linux".to_owned());
        let is_test = installable.contains("#checks.")
            || installable.contains("#nixosTests.")
            || is_kvm_installable(installable, &nix_build_config.kvm_installables);
        for &trigger_event in nix_build_triggers() {
            inventory.insert(GateKey {
                package: None,
                features: BTreeSet::new(),
                default_features_mode: DefaultFeaturesMode::NotApplicable,
                target: target.clone(),
                toolchain: "nix".to_owned(),
                command_kind: GateCommandKind::NixBuild,
                include_tests: is_test,
                nix_installable: Some(installable.clone()),
                required_capabilities: caps.clone(),
                trigger_event,
            });
            if is_oci_installable(installable, &nix_build_config.oci_installables) {
                inventory.insert(GateKey {
                    package: None,
                    features: BTreeSet::new(),
                    default_features_mode: DefaultFeaturesMode::NotApplicable,
                    target: target.clone(),
                    toolchain: "skopeo".to_owned(),
                    command_kind: GateCommandKind::NixOciInspect,
                    include_tests: false,
                    nix_installable: Some(installable.clone()),
                    required_capabilities: caps.clone(),
                    trigger_event,
                });
            }
        }
    }
}

/// Build the exact consolidated Rust execution plan and formally prove gate
/// equivalence against the unconsolidated workspace inventory.
pub fn plan_consolidated_rust_ci(
    packages: &[Package],
    options: &CiOptions,
    self_check_enabled: bool,
) -> Result<ConsolidatedRustPlan> {
    let selected: Vec<&Package> = packages
        .iter()
        .filter(|pkg| !options.exclude_packages.contains(&pkg.name))
        .collect();
    ensure!(
        !selected.is_empty(),
        "consolidated Rust CI requires at least one non-excluded package"
    );
    for package in &selected {
        options.validate_msrv(package)?;
    }
    let owned_selected: Vec<Package> = selected.iter().map(|pkg| (*pkg).clone()).collect();
    let before_inventory = compute_unconsolidated_inventory(
        &owned_selected,
        options,
        self_check_enabled,
        &[],
        &NixBuildConfig::default(),
    );
    let decision = analyze_workspace_aggregate_eligibility(&owned_selected, options);

    let prefix = command_prefix(Runtime::Nix);
    let harness = if options.with_nextest {
        "cargo nextest run"
    } else {
        "cargo test"
    };
    let no_fail_fast = if options.single_pass {
        " --no-fail-fast"
    } else {
        ""
    };

    let mut after_inventory = GateInventory::default();
    append_rust_repo_gates(&mut after_inventory, options, self_check_enabled);

    let mut recorded_steps = Vec::new();
    let include_cargo_package = options.workspace_strategy != WorkspaceStrategy::Aggregate;

    if options.check_command.is_some() {
        let command = project_check_command(
            Runtime::Nix,
            options.check_command.as_deref().unwrap_or_default(),
        );
        recorded_steps.push(RecordedGateStep {
            gate_id: "project-check".to_owned(),
            display_name: "Project checks".to_owned(),
            command,
            keys: default_rust_triggers()
                .iter()
                .map(|&trigger_event| GateKey {
                    package: None,
                    features: BTreeSet::new(),
                    default_features_mode: DefaultFeaturesMode::NotApplicable,
                    target: "workspace".to_owned(),
                    toolchain: "nix-devshell".to_owned(),
                    command_kind: GateCommandKind::ProjectCheck,
                    include_tests: true,
                    nix_installable: None,
                    required_capabilities: cpu_caps(),
                    trigger_event,
                })
                .collect(),
        });
    } else if decision == WorkspaceAggregateDecision::WorkspaceAggregate {
        let mut agg_opts = options.clone();
        agg_opts.workspace_strategy = WorkspaceStrategy::Aggregate;
        let representative = &owned_selected[0];
        let test_targets = unit_test_target_args(representative, &agg_opts);
        let clippy_target_args = clippy_targets(representative, &agg_opts);
        let feat_args = feature_args(&agg_opts, None, false);

        if options.om_ci != OmCiMode::Replace {
            let mut test_keys = Vec::new();
            let mut clippy_keys = Vec::new();
            for pkg in &owned_selected {
                let mut member_keys = member_gate_keys_for_package(pkg, options, false);
                for key in member_keys.drain(..) {
                    if key.default_features_mode == DefaultFeaturesMode::NoDefaultFeatures {
                        // `--workspace` does not execute isolated `--no-default-features`
                        // passes; leaving this out ensures the prover fails if aggregate
                        // mode were ever chosen for a crate needing no-default verification.
                        continue;
                    }
                    match key.command_kind {
                        GateCommandKind::CargoTest | GateCommandKind::CargoNextest => {
                            test_keys.push(key);
                        }
                        GateCommandKind::CargoClippy => clippy_keys.push(key),
                        _ => {}
                    }
                }
            }
            for key in &test_keys {
                after_inventory.insert(key.clone());
            }
            recorded_steps.push(RecordedGateStep {
                gate_id: "workspace:test".to_owned(),
                display_name: "Test workspace (feature-graph equivalent)".to_owned(),
                command: format!(
                    "{prefix}{harness}{no_fail_fast} --workspace{test_targets}{feat_args}"
                ),
                keys: test_keys,
            });

            if options.with_docs {
                let mut doc_keys = Vec::new();
                for pkg in &owned_selected {
                    for &trigger_event in default_rust_triggers() {
                        let key = GateKey {
                            package: Some(pkg.name.clone()),
                            features: pkg.features.keys().cloned().collect(),
                            default_features_mode: DefaultFeaturesMode::AllFeatures,
                            target: "doc".to_owned(),
                            toolchain: "nix-docs".to_owned(),
                            command_kind: GateCommandKind::CargoDoc,
                            include_tests: false,
                            nix_installable: None,
                            required_capabilities: cpu_caps(),
                            trigger_event,
                        };
                        after_inventory.insert(key.clone());
                        doc_keys.push(key);
                    }
                }
                recorded_steps.push(RecordedGateStep {
                    gate_id: "workspace:doc".to_owned(),
                    display_name: "Build workspace docs".to_owned(),
                    command: format!(
                        "{}cargo doc --workspace --no-deps --all-features",
                        docs_command_prefix(Runtime::Nix)
                    ),
                    keys: doc_keys,
                });
            }

            for key in &clippy_keys {
                after_inventory.insert(key.clone());
            }
            recorded_steps.push(RecordedGateStep {
                gate_id: "workspace:clippy".to_owned(),
                display_name: "Clippy workspace (feature-graph equivalent)".to_owned(),
                command: format!(
                    "{prefix}cargo clippy --workspace{clippy_target_args}{feat_args} -- --deny warnings"
                ),
                keys: clippy_keys,
            });
        } else if options.with_docs {
            let mut doc_keys = Vec::new();
            for pkg in &owned_selected {
                for &trigger_event in default_rust_triggers() {
                    let key = GateKey {
                        package: Some(pkg.name.clone()),
                        features: pkg.features.keys().cloned().collect(),
                        default_features_mode: DefaultFeaturesMode::AllFeatures,
                        target: "doc".to_owned(),
                        toolchain: "nix-docs".to_owned(),
                        command_kind: GateCommandKind::CargoDoc,
                        include_tests: false,
                        nix_installable: None,
                        required_capabilities: cpu_caps(),
                        trigger_event,
                    };
                    after_inventory.insert(key.clone());
                    doc_keys.push(key);
                }
            }
            recorded_steps.push(RecordedGateStep {
                gate_id: "workspace:doc".to_owned(),
                display_name: "Build workspace docs".to_owned(),
                command: format!(
                    "{}cargo doc --workspace --no-deps --all-features",
                    docs_command_prefix(Runtime::Nix)
                ),
                keys: doc_keys,
            });
        }
    } else {
        // Sequential per-package execution inside one warm pod.
        let mut member_opts = options.clone();
        member_opts.workspace_strategy = WorkspaceStrategy::Members;

        for pkg in &owned_selected {
            let pkg_word = shell_word(&pkg.name);
            let no_default = needs_no_default_pass(pkg, &member_opts);
            let primary_features = effective_package_features(pkg, options);
            let primary_mode = primary_feature_mode(options);
            let test_targets = unit_test_target_args(pkg, &member_opts);
            let test_target_label = package_target_label(pkg, &member_opts);
            let clippy_target_args = clippy_targets(pkg, &member_opts);
            let clippy_target_label = package_clippy_target_label(pkg, &member_opts);
            let test_kind = if options.with_nextest {
                GateCommandKind::CargoNextest
            } else {
                GateCommandKind::CargoTest
            };
            let primary_feat_flag = if options.all_features {
                " --all-features".to_owned()
            } else if let Some(explicit) = options.package_features.get(&pkg.name)
                && !explicit.is_empty()
            {
                format!(" --features {}", shell_word(&explicit.join(",")))
            } else {
                String::new()
            };

            if options.om_ci != OmCiMode::Replace {
                let test_keys: Vec<_> = default_rust_triggers()
                    .iter()
                    .map(|&trigger_event| GateKey {
                        package: Some(pkg.name.clone()),
                        features: primary_features.clone(),
                        default_features_mode: primary_mode,
                        target: test_target_label.clone(),
                        toolchain: "nix-devshell".to_owned(),
                        command_kind: test_kind,
                        include_tests: true,
                        nix_installable: None,
                        required_capabilities: cpu_caps(),
                        trigger_event,
                    })
                    .collect();
                for key in &test_keys {
                    after_inventory.insert(key.clone());
                }
                recorded_steps.push(RecordedGateStep {
                    gate_id: format!("pkg:{}:test", pkg.name),
                    display_name: format!("Test {}", pkg.name),
                    command: format!(
                        "{prefix}{harness}{no_fail_fast} -p {pkg_word}{test_targets}{primary_feat_flag}"
                    ),
                    keys: test_keys,
                });

                if no_default {
                    let nd_keys: Vec<_> = default_rust_triggers()
                        .iter()
                        .map(|&trigger_event| GateKey {
                            package: Some(pkg.name.clone()),
                            features: BTreeSet::new(),
                            default_features_mode: DefaultFeaturesMode::NoDefaultFeatures,
                            target: test_target_label.clone(),
                            toolchain: "nix-devshell".to_owned(),
                            command_kind: test_kind,
                            include_tests: true,
                            nix_installable: None,
                            required_capabilities: cpu_caps(),
                            trigger_event,
                        })
                        .collect();
                    for key in &nd_keys {
                        after_inventory.insert(key.clone());
                    }
                    recorded_steps.push(RecordedGateStep {
                        gate_id: format!("pkg:{}:test-no-default-features", pkg.name),
                        display_name: format!("Test {} (no default features)", pkg.name),
                        command: format!(
                            "{prefix}{harness}{no_fail_fast} -p {pkg_word}{test_targets} --no-default-features"
                        ),
                        keys: nd_keys,
                    });
                }

                if options.with_nextest && !options.unit_tests_only && pkg.has_doctests() {
                    let doc_test_keys: Vec<_> = default_rust_triggers()
                        .iter()
                        .map(|&trigger_event| GateKey {
                            package: Some(pkg.name.clone()),
                            features: primary_features.clone(),
                            default_features_mode: primary_mode,
                            target: "--doc".to_owned(),
                            toolchain: "nix-devshell".to_owned(),
                            command_kind: GateCommandKind::CargoDoctest,
                            include_tests: true,
                            nix_installable: None,
                            required_capabilities: cpu_caps(),
                            trigger_event,
                        })
                        .collect();
                    for key in &doc_test_keys {
                        after_inventory.insert(key.clone());
                    }
                    recorded_steps.push(RecordedGateStep {
                        gate_id: format!("pkg:{}:doctest", pkg.name),
                        display_name: format!("Doctests {}", pkg.name),
                        command: format!(
                            "{prefix}cargo test --doc -p {pkg_word}{primary_feat_flag}"
                        ),
                        keys: doc_test_keys,
                    });

                    if no_default {
                        let nd_doc_keys: Vec<_> = default_rust_triggers()
                            .iter()
                            .map(|&trigger_event| GateKey {
                                package: Some(pkg.name.clone()),
                                features: BTreeSet::new(),
                                default_features_mode: DefaultFeaturesMode::NoDefaultFeatures,
                                target: "--doc".to_owned(),
                                toolchain: "nix-devshell".to_owned(),
                                command_kind: GateCommandKind::CargoDoctest,
                                include_tests: true,
                                nix_installable: None,
                                required_capabilities: cpu_caps(),
                                trigger_event,
                            })
                            .collect();
                        for key in &nd_doc_keys {
                            after_inventory.insert(key.clone());
                        }
                        recorded_steps.push(RecordedGateStep {
                            gate_id: format!("pkg:{}:doctest-no-default-features", pkg.name),
                            display_name: format!("Doctests {} (no default features)", pkg.name),
                            command: format!(
                                "{prefix}cargo test --doc -p {pkg_word} --no-default-features"
                            ),
                            keys: nd_doc_keys,
                        });
                    }
                }
            }

            if options.with_msrv
                && let Some(msrv) = &pkg.rust_version
            {
                let msrv_keys: Vec<_> = default_rust_triggers()
                    .iter()
                    .map(|&trigger_event| GateKey {
                        package: Some(pkg.name.clone()),
                        features: primary_features.clone(),
                        default_features_mode: primary_mode,
                        target: "--all-targets".to_owned(),
                        toolchain: format!("msrv-{msrv}"),
                        command_kind: GateCommandKind::CargoMsrv,
                        include_tests: false,
                        nix_installable: None,
                        required_capabilities: cpu_caps(),
                        trigger_event,
                    })
                    .collect();
                for key in &msrv_keys {
                    after_inventory.insert(key.clone());
                }
                let mut msrv_opts = member_opts.clone();
                msrv_opts.package_scoped = true;
                recorded_steps.push(RecordedGateStep {
                    gate_id: format!("pkg:{}:msrv", pkg.name),
                    display_name: format!("Check MSRV {}", pkg.name),
                    command: msrv_check_command(Runtime::Nix, pkg, &msrv_opts, false),
                    keys: msrv_keys,
                });
            }

            if options.with_docs {
                let doc_keys: Vec<_> = default_rust_triggers()
                    .iter()
                    .map(|&trigger_event| GateKey {
                        package: Some(pkg.name.clone()),
                        features: pkg.features.keys().cloned().collect(),
                        default_features_mode: DefaultFeaturesMode::AllFeatures,
                        target: "doc".to_owned(),
                        toolchain: "nix-docs".to_owned(),
                        command_kind: GateCommandKind::CargoDoc,
                        include_tests: false,
                        nix_installable: None,
                        required_capabilities: cpu_caps(),
                        trigger_event,
                    })
                    .collect();
                for key in &doc_keys {
                    after_inventory.insert(key.clone());
                }
                recorded_steps.push(RecordedGateStep {
                    gate_id: format!("pkg:{}:doc", pkg.name),
                    display_name: format!("Build docs {}", pkg.name),
                    command: format!(
                        "{}cargo doc -p {pkg_word} --no-deps --all-features",
                        docs_command_prefix(Runtime::Nix)
                    ),
                    keys: doc_keys,
                });
            }

            if options.om_ci != OmCiMode::Replace {
                let clippy_keys: Vec<_> = default_rust_triggers()
                    .iter()
                    .map(|&trigger_event| GateKey {
                        package: Some(pkg.name.clone()),
                        features: primary_features.clone(),
                        default_features_mode: primary_mode,
                        target: clippy_target_label.clone(),
                        toolchain: "nix-devshell".to_owned(),
                        command_kind: GateCommandKind::CargoClippy,
                        include_tests: options.clippy_all_targets,
                        nix_installable: None,
                        required_capabilities: cpu_caps(),
                        trigger_event,
                    })
                    .collect();
                for key in &clippy_keys {
                    after_inventory.insert(key.clone());
                }
                recorded_steps.push(RecordedGateStep {
                    gate_id: format!("pkg:{}:clippy", pkg.name),
                    display_name: format!("Clippy {}", pkg.name),
                    command: format!(
                        "{prefix}cargo clippy -p {pkg_word}{clippy_target_args}{primary_feat_flag} -- --deny warnings"
                    ),
                    keys: clippy_keys,
                });

                if no_default {
                    let nd_clippy_keys: Vec<_> = default_rust_triggers()
                        .iter()
                        .map(|&trigger_event| GateKey {
                            package: Some(pkg.name.clone()),
                            features: BTreeSet::new(),
                            default_features_mode: DefaultFeaturesMode::NoDefaultFeatures,
                            target: clippy_target_label.clone(),
                            toolchain: "nix-devshell".to_owned(),
                            command_kind: GateCommandKind::CargoClippy,
                            include_tests: options.clippy_all_targets,
                            nix_installable: None,
                            required_capabilities: cpu_caps(),
                            trigger_event,
                        })
                        .collect();
                    for key in &nd_clippy_keys {
                        after_inventory.insert(key.clone());
                    }
                    recorded_steps.push(RecordedGateStep {
                        gate_id: format!("pkg:{}:clippy-no-default-features", pkg.name),
                        display_name: format!("Clippy {} (no default features)", pkg.name),
                        command: format!(
                            "{prefix}cargo clippy -p {pkg_word}{clippy_target_args} --no-default-features -- --deny warnings"
                        ),
                        keys: nd_clippy_keys,
                    });
                }

                if include_cargo_package && pkg.is_publishable() {
                    let pkg_keys: Vec<_> = default_rust_triggers()
                        .iter()
                        .map(|&trigger_event| GateKey {
                            package: Some(pkg.name.clone()),
                            features: BTreeSet::new(),
                            default_features_mode: DefaultFeaturesMode::NotApplicable,
                            target: "package".to_owned(),
                            toolchain: "nix-devshell".to_owned(),
                            command_kind: GateCommandKind::CargoPackage,
                            include_tests: false,
                            nix_installable: None,
                            required_capabilities: cpu_caps(),
                            trigger_event,
                        })
                        .collect();
                    for key in &pkg_keys {
                        after_inventory.insert(key.clone());
                    }
                    recorded_steps.push(RecordedGateStep {
                        gate_id: format!("pkg:{}:package", pkg.name),
                        display_name: format!("Package crate {}", pkg.name),
                        command: format!(
                            "{prefix}cargo package -p {pkg_word} --allow-dirty --list"
                        ),
                        keys: pkg_keys,
                    });
                }
            }
        }
    }

    if let Err(diff) = before_inventory.verify_equivalent(&after_inventory) {
        bail!("{diff}");
    }

    Ok(ConsolidatedRustPlan {
        decision,
        before_inventory,
        after_inventory,
        recorded_steps,
    })
}

/// Partition declared `nix_builds` into `[ci.nix_build].groups` for
/// `k8s_consolidation = "consolidated"`:
/// - `capture_results = true`
/// - `max_parallel = Some(1)` (at most 1 concurrent Nix group per revision)
/// - `fail-fast: false` (enforced by `nix_groups::render`)
/// - grouped by system + compatible dependency closure, isolating KVM VM tests
///   into their own dedicated KVM group (`nix-kvm` / `nix-kvm-<system>`).
pub fn plan_consolidated_nix_groups(
    installables: &[String],
    base: &NixBuildConfig,
) -> Result<NixBuildConfig> {
    ensure!(
        !installables.is_empty(),
        "consolidated Nix group planning requires at least one installable"
    );
    base.validate_runtime_inputs(crate::config::K8sConsolidation::Consolidated)?;
    let before = {
        let mut inv = GateInventory::default();
        append_nix_installable_gates(&mut inv, installables, base);
        inv
    };

    let any_explicit_or_named_kvm = installables
        .iter()
        .any(|inst| is_kvm_installable(inst, &base.kvm_installables));
    let resolve_system = |inst: &str| -> Result<String> {
        if base.system_runners.is_empty() {
            Ok(infer_installable_system(inst).unwrap_or_else(|| "x86_64-linux".to_owned()))
        } else {
            Ok(base.installable_system(inst)?.to_owned())
        }
    };
    let installable_is_kvm = |inst: &str| -> Result<bool> {
        let system = resolve_system(inst)?;
        Ok(system == "x86_64-linux"
            && (is_kvm_installable(inst, &base.kvm_installables)
                || (base.kvm && !any_explicit_or_named_kvm)))
    };

    let mut groups: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut has_kvm_group = false;
    if base.groups.is_empty() {
        let mut buckets: BTreeMap<(String, bool), Vec<String>> = BTreeMap::new();
        for inst in installables {
            let system = resolve_system(inst)?;
            let is_kvm = installable_is_kvm(inst)?;
            buckets
                .entry((system, is_kvm))
                .or_default()
                .push(inst.clone());
        }
        let systems: BTreeSet<&str> = buckets.keys().map(|(sys, _)| sys.as_str()).collect();
        let multi_system = systems.len() > 1 || !base.system_runners.is_empty();

        for ((system, is_kvm), members) in buckets {
            if is_kvm {
                has_kvm_group = true;
            }
            let group_name = match (is_kvm, multi_system) {
                (true, false) => "nix-kvm".to_owned(),
                (true, true) => format!("nix-kvm-{system}"),
                (false, false) => "nix-cpu".to_owned(),
                (false, true) => format!("nix-cpu-{system}"),
            };
            groups.insert(group_name, members);
        }
    } else {
        // Preserve user-declared [ci.nix_build.groups] boundaries (e.g. heavy
        // patched-kernel VM isolation or family-scoped cargoArtifacts), splitting
        // only an explicit group that mixes KVM and non-KVM installables.
        base.validate_groups(installables)?;
        let existing_names: BTreeSet<String> = base.groups.keys().cloned().collect();
        for (name, members) in &base.groups {
            let mut kvm_members = Vec::new();
            let mut ordinary_members = Vec::new();
            for inst in members {
                if installable_is_kvm(inst)? {
                    kvm_members.push(inst.clone());
                } else {
                    ordinary_members.push(inst.clone());
                }
            }
            if kvm_members.is_empty() {
                groups.insert(name.clone(), ordinary_members);
            } else if ordinary_members.is_empty() {
                has_kvm_group = true;
                groups.insert(name.clone(), kvm_members);
            } else {
                has_kvm_group = true;
                groups.insert(name.clone(), ordinary_members);
                let mut kvm_name = format!("{name}-kvm");
                let mut suffix = 2usize;
                while existing_names.contains(&kvm_name) || groups.contains_key(&kvm_name) {
                    kvm_name = format!("{name}-kvm-{suffix}");
                    suffix += 1;
                }
                groups.insert(kvm_name, kvm_members);
            }
        }
    }
    let mut consolidated = base.clone();
    consolidated.groups = groups;
    consolidated.capture_results = true;
    consolidated.max_parallel = Some(1);
    consolidated.kvm = base.kvm || has_kvm_group;

    // Prove gate-equivalence across the partitioned groups.
    let partitioned_installables: Vec<String> =
        consolidated.groups.values().flatten().cloned().collect();
    let after = {
        let mut inv = GateInventory::default();
        append_nix_installable_gates(&mut inv, &partitioned_installables, &consolidated);
        inv
    };
    if let Err(diff) = before.verify_equivalent(&after) {
        bail!("consolidated Nix group partitioning broke gate equivalence:\n{diff}");
    }
    consolidated.validate_groups(installables)?;
    Ok(consolidated)
}

/// Render the single consolidated Linux Rust qualification workflow
/// (`.github/workflows/ci.yaml`) with **1** Rust qualification job and final
/// gate-outcome assertion step.
///
/// Publish/release workflows are intentionally excluded from this function so
/// callers render them separately via `non_qualification_files` with a proven
/// byte-identical diff.
#[allow(
    clippy::too_many_arguments,
    reason = "Mirror primary CI rendering inputs plus workspace package slice"
)]
pub fn render_consolidated_rust_workflow(
    packages: &[Package],
    self_check: SelfCheckOptions<'_>,
    runners: &ResolvedCiRunners,
    options: &CiOptions,
    k8s: K8sProfileContext,
) -> Result<(GeneratedFile, ConsolidatedRustPlan)> {
    ensure!(
        k8s.profile == RunnerProfile::CanixK8sV1,
        "consolidated K8s Rust workflow requires runner_profile = \"canix-k8s-v1\""
    );
    let mut repo_options = options.clone();
    repo_options.runner_profile = Some(k8s.profile);
    repo_options.k8s_consolidation = crate::config::K8sConsolidation::Consolidated;
    repo_options.allow_public_k8s_pool = k8s.allow_public_k8s_pool;
    repo_options.repository_checks = true;
    repo_options.package_scoped = false;
    let options = &repo_options;
    let plan = plan_consolidated_rust_ci(packages, &repo_options, self_check.enabled)?;
    let representative = packages
        .iter()
        .find(|pkg| !options.exclude_packages.contains(&pkg.name))
        .expect("plan_consolidated_rust_ci validated non-empty packages");

    let legacy_docker_primary = options
        .check_command
        .as_deref()
        .is_some_and(is_legacy_docker_command)
        || options
            .extra_setup
            .iter()
            .any(|s| is_legacy_docker_command(s));
    let job_k8s = (!legacy_docker_primary).then_some(k8s);
    let primary_needs_kvm = job_k8s.is_some()
        && options.k8s_kvm_primary
        && if options.independent_lanes {
            super::independent_lanes::realization_enabled(&repo_options)
        } else {
            options.om_ci != OmCiMode::Replace
                && repo_options.flake_check_command() == Some("nix flake check")
        };
    let hosted_fallback = hosted_ubuntu_fallback(&runners.ci);
    let job_runs_on = if let Some(job_k8s) = job_k8s {
        if primary_needs_kvm {
            kvm_runs_on_expr(hosted_fallback)
        } else {
            let job_has_secrets = !options.required_secrets.is_empty()
                || env_references_secrets(&options.extra_env)
                || options
                    .extra_setup
                    .iter()
                    .chain(options.check_command.iter())
                    .any(|s| text_references_secrets(s));
            cpu_runs_on_expr(
                hosted_fallback,
                job_k8s.allow_public_k8s_pool,
                job_has_secrets,
            )
        }
    } else {
        runs_on(&runners.ci)
    };

    let mut workflow = String::new();
    push_generated_workflow_header(&mut workflow);
    push_required_secrets_header(&mut workflow, &options.required_secrets);
    workflow.push_str("name: CI\n\non:\n  push:\n");
    push_ci_branches(&mut workflow, &options.push_branches);
    workflow.push_str("    tags-ignore: [\"**\"]\n  pull_request:\n  workflow_dispatch:\n\n");
    push_github_read_permissions(&mut workflow, Platform::Github);
    push_k8s_concurrency(&mut workflow);
    workflow.push_str("jobs:\n  test:\n");
    push_docs_gate_keys(&mut workflow, Platform::Github, &[]);
    writeln!(workflow, "    runs-on: {job_runs_on}").expect("write");

    // Strip hosted 2-core CARGO_BUILD_JOBS clamp from job env on ARC-routed jobs;
    // restore it in a hosted-only step BEFORE `Verify required environment`.
    let mut hosted_jobs_clamp: Option<String> = None;
    let filtered_env: Vec<(String, String)>;
    let job_env = if job_k8s.is_some() {
        let (remaining, clamp) = partition_hosted_cargo_jobs_clamp(&options.extra_env);
        hosted_jobs_clamp = clamp;
        filtered_env = remaining;
        &filtered_env[..]
    } else {
        &options.extra_env[..]
    };
    push_job_env(&mut workflow, Platform::Github, Runtime::Nix, job_env, true);
    workflow.push_str("    steps:\n");
    let checkout_version =
        github_action_version(Some(&runners.ci), CHECKOUT_VERSION, CHECKOUT_COMPAT_VERSION);
    push_k8s_checkout_step(&mut workflow, checkout_version);
    if let Some(jobs) = &hosted_jobs_clamp {
        push_hosted_cargo_jobs_clamp_step(&mut workflow, jobs);
    }
    push_required_env_step(&mut workflow, &options.required_env);
    if job_k8s.is_some() {
        push_k8s_nix_setup_steps(
            &mut workflow,
            &options.ci_nix_substituters,
            &options.ci_nix_trusted_public_keys,
            options.nix_setup_action_ref.as_ref(),
        );
        if primary_needs_kvm {
            push_k8s_kvm_steps(&mut workflow, false, false);
        }
    } else {
        push_install_nix_step_with_cache(
            &mut workflow,
            Platform::Github,
            &options.ci_nix_substituters,
            &options.ci_nix_trusted_public_keys,
            options.nix_setup_action_ref.as_ref(),
        );
    }
    push_nix_cargo_cache_steps(
        &mut workflow,
        Platform::Github,
        &runners.ci,
        options,
        "test",
    );
    push_nix_cargo_bin_path_step(&mut workflow);
    if job_k8s.is_some() {
        push_k8s_extra_setup_steps(&mut workflow, &options.extra_setup);
    } else {
        push_extra_setup_steps(&mut workflow, &options.extra_setup);
    }

    // Chunk consolidated step scripts well below GitHub Actions' 21,000-character
    // per-step `run:` limit, and fall back from RUNNER_TEMP to TMPDIR / /tmp for
    // local script replays (`scripts/ci-local.sh`).
    let max_step_run_bytes: usize = 14_000;
    if !plan.recorded_steps.is_empty() {
        let init_header_first = "          set -euo pipefail\n          gate_tmp=\"${RUNNER_TEMP:-${TMPDIR:-/tmp}}\"\n          expected=\"$gate_tmp/simit-expected-gates.txt\"\n          outcomes=\"$gate_tmp/simit-gate-outcomes.tsv\"\n          : > \"$expected\"\n          : > \"$outcomes\"\n";
        let init_header_next = "          set -euo pipefail\n          gate_tmp=\"${RUNNER_TEMP:-${TMPDIR:-/tmp}}\"\n          expected=\"$gate_tmp/simit-expected-gates.txt\"\n";
        let mut init_batches: Vec<String> = Vec::new();
        let mut current = init_header_first.to_owned();
        for step in &plan.recorded_steps {
            let line = format!(
                "          printf '%s\\n' {} >> \"$expected\"\n",
                shell_word(&step.gate_id)
            );
            if current.len() + line.len() > max_step_run_bytes
                && current.len() > init_header_next.len()
            {
                init_batches.push(std::mem::take(&mut current));
                current.push_str(init_header_next);
            }
            current.push_str(&line);
        }
        init_batches.push(current);
        let total_init = init_batches.len();
        for (idx, body) in init_batches.into_iter().enumerate() {
            if total_init == 1 {
                workflow.push_str(
                    "      - name: Initialize consolidated gate inventory\n        shell: bash\n        run: |\n",
                );
            } else {
                writeln!(
                    workflow,
                    "      - name: Initialize consolidated gate inventory (batch {}/{total_init})\n        shell: bash\n        run: |",
                    idx + 1
                )
                .expect("write");
            }
            workflow.push_str(&body);
            workflow.push('\n');
        }
    }

    // Repository-wide checks, qualification batches, and self-checks (executed
    // once inside the warm pod). When `single_pass = true`, wrap all check
    // steps with `apply_single_pass_job_steps` so every check runs non-bailing
    // and fails closed at the terminal finalizer before NAR quarantine.
    let mut check_steps = String::new();
    if options.check_command.is_none() {
        write!(
            check_steps,
            "      - name: Format check\n        run: |\n          # shellcheck disable=SC2016\n          {NIX_FORMAT_COMMAND}\n\n"
        )
        .expect("write");
        push_quality_ci_steps(&mut check_steps, Runtime::Nix, &repo_options);
    }
    if options.independent_lanes {
        super::push_flake_wiring_check_step(&mut check_steps, &repo_options);
        if super::independent_lanes::evaluation_enabled(Runtime::Nix, &repo_options) {
            check_steps.push_str(super::independent_lanes::EVALUATION_STEP);
        }
        if super::independent_lanes::realization_enabled(&repo_options) {
            check_steps.push_str(super::independent_lanes::REALIZATION_STEP);
        }
    } else {
        super::push_nix_check_steps(&mut check_steps, &repo_options);
    }
    if options.om_ci != OmCiMode::Off {
        push_om_ci_step(&mut check_steps, &repo_options);
    }
    if options.with_nextest && options.check_command.is_none() && options.om_ci != OmCiMode::Replace
    {
        check_steps.push_str(
            "      - name: Check nextest tool\n        run: nix develop -c cargo-nextest --version\n\n",
        );
    }

    // Execute all planned workspace/per-package gates sequentially inside the
    // single warm pod, chunked below GitHub's 21,000-character per-step cap.
    if !plan.recorded_steps.is_empty() {
        let run_header = "          set -euo pipefail\n          gate_tmp=\"${RUNNER_TEMP:-${TMPDIR:-/tmp}}\"\n          outcomes=\"$gate_tmp/simit-gate-outcomes.tsv\"\n          failed=0\n          run_gate() {\n            local gate_id=\"$1\"\n            local cmd=\"$2\"\n            echo \"::group::Gate $gate_id\"\n            if bash -euo pipefail -c \"$cmd\"; then\n              printf '%s\\tpass\\n' \"$gate_id\" >> \"$outcomes\"\n            else\n              printf '%s\\tfail\\n' \"$gate_id\" >> \"$outcomes\"\n              failed=1\n            fi\n            echo \"::endgroup::\"\n          }\n";
        let run_footer = "          exit \"$failed\"\n\n";
        let mut run_batches: Vec<String> = Vec::new();
        let mut current = run_header.to_owned();
        for step in &plan.recorded_steps {
            let line = format!(
                "          run_gate {} {}\n",
                shell_word(&step.gate_id).replace('\n', "\n          "),
                shell_word(&step.command).replace('\n', "\n          ")
            );
            if current.len() + line.len() + run_footer.len() > max_step_run_bytes
                && current.len() > run_header.len()
            {
                current.push_str(run_footer);
                run_batches.push(std::mem::take(&mut current));
                current.push_str(run_header);
            }
            current.push_str(&line);
        }
        current.push_str(run_footer);
        run_batches.push(current);
        let total_run = run_batches.len();
        for (idx, body) in run_batches.into_iter().enumerate() {
            if total_run == 1 {
                check_steps.push_str(
                    "      - name: Run consolidated workspace qualification gates\n        shell: bash\n        run: |\n",
                );
            } else {
                writeln!(
                    check_steps,
                    "      - name: Run consolidated workspace qualification gates (batch {}/{total_run})",
                    idx + 1
                )
                .expect("write");
                if idx > 0 && !options.single_pass {
                    writeln!(
                        check_steps,
                        "        if: {}",
                        StepCondition::NotCancelled.wrapped()
                    )
                    .expect("write");
                }
                check_steps.push_str("        shell: bash\n        run: |\n");
            }
            check_steps.push_str(&body);
        }
    }
    if self_check.enabled {
        push_self_check_steps(
            &mut check_steps,
            Platform::Github,
            Runtime::Nix,
            self_check,
            &repo_options,
        );
    }
    if options.single_pass {
        workflow.push_str(&super::apply_single_pass_job_steps(&check_steps));
    } else {
        workflow.push_str(&check_steps);
    }
    // Final check step asserting that every planned gate outcome was recorded
    // and passed (failing hard if any gate outcome is absent or non-pass).
    if !plan.recorded_steps.is_empty() {
        write!(
            workflow,
            "      - name: Assert all consolidated gate outcomes\n        if: {}\n        shell: bash\n        run: |\n          set -euo pipefail\n          gate_tmp=\"${{RUNNER_TEMP:-${{TMPDIR:-/tmp}}}}\"\n          expected=\"$gate_tmp/simit-expected-gates.txt\"\n          outcomes=\"$gate_tmp/simit-gate-outcomes.tsv\"\n          test -s \"$expected\" || {{ echo \"FATAL: missing expected gate list\" >&2; exit 1; }}\n          test -s \"$outcomes\" || {{ echo \"FATAL: missing consolidated gate outcomes ledger\" >&2; exit 1; }}\n          missing=0\n          failed=0\n          while IFS= read -r gate_id; do\n            [ -n \"$gate_id\" ] || continue\n            status=\"$(awk -F'\\t' -v id=\"$gate_id\" '$1 == id {{ s = $2 }} END {{ print s }}' \"$outcomes\")\"\n            if [ -z \"$status\" ]; then\n              echo \"FATAL: missing consolidated gate outcome: $gate_id\" >&2\n              missing=$((missing + 1))\n            elif [ \"$status\" != \"pass\" ]; then\n              echo \"FATAL: failed consolidated gate outcome: $gate_id ($status)\" >&2\n              failed=$((failed + 1))\n            fi\n          done < \"$expected\"\n          if [ \"$missing\" -ne 0 ] || [ \"$failed\" -ne 0 ]; then\n            echo \"FATAL: consolidated gate assertion failed (missing=$missing failed=$failed)\" >&2\n            exit 1\n          fi\n\n",
            StepCondition::NotCancelled.wrapped()
        )
        .expect("write");
    }

    if job_k8s.is_some() {
        push_quarantined_nar_output_step(&mut workflow, "ci", false);
    }
    super::push_nix_cargo_cache_save(&mut workflow, options);
    push_sccache_stats_step(&mut workflow, Platform::Github, Runtime::Nix);
    push_required_gate_jobs(
        &mut workflow,
        Platform::Github,
        Runtime::Nix,
        representative,
        runners,
        options,
        super::GateSchedule::Consolidated,
    );
    trim_trailing_blank_lines(&mut workflow);
    push_docs_gate_job(&mut workflow, Platform::Github, checkout_version, None);

    ensure!(
        workflow.len() <= 500_000,
        "consolidated CI workflow exceeds GitHub's 500000-byte workflow limit (rendered {} bytes)",
        workflow.len()
    );
    validate_qualification_workflow_security(&workflow, k8s.allow_public_k8s_pool)?;
    // Enforce GitHub Actions' per-step `run:` character limit (< 21,000 chars).
    let parsed_wf: serde_yaml::Value = serde_yaml::from_str(&workflow)?;
    if let Some(jobs) = parsed_wf
        .get("jobs")
        .and_then(serde_yaml::Value::as_mapping)
    {
        for (job_key, job_val) in jobs {
            let job_name = job_key.as_str().unwrap_or("<unnamed>");
            for step in job_val
                .get("steps")
                .and_then(serde_yaml::Value::as_sequence)
                .into_iter()
                .flatten()
            {
                if let Some(run) = step.get("run").and_then(serde_yaml::Value::as_str) {
                    let step_name = step
                        .get("name")
                        .and_then(serde_yaml::Value::as_str)
                        .unwrap_or("<unnamed>");
                    ensure!(
                        run.chars().count() <= 20_000,
                        "consolidated CI job `{job_name}` step `{step_name}` exceeds GitHub's 20,000-character step limit (rendered {} chars)",
                        run.chars().count()
                    );
                }
            }
        }
    }

    Ok((
        GeneratedFile {
            relative_path: PathBuf::from(".github/workflows/ci.yaml"),
            content: workflow,
        },
        plan,
    ))
}

/// Emit `extra_setup` steps under `canix-k8s-v1`, gating hosted-only disk-delete
/// or `sudo` workarounds on `runner.environment != 'self-hosted'` while leaving
/// portable project setup steps unconditional.
pub fn push_k8s_extra_setup_steps(workflow: &mut String, extra_setup: &[String]) {
    push_k8s_extra_setup_steps_with_context(workflow, extra_setup, |_| {});
}

/// Emit `extra_setup` steps under `canix-k8s-v1` with optional extra step context
/// (such as producer env blocks in grouped Nix builds).
pub fn push_k8s_extra_setup_steps_with_context(
    workflow: &mut String,
    extra_setup: &[String],
    mut context: impl FnMut(&mut String),
) {
    for (index, command) in extra_setup.iter().enumerate() {
        let hosted_only = is_hosted_only_extra_setup(command);
        workflow.push_str("      - name: Project setup");
        if extra_setup.len() > 1 {
            write!(workflow, " {}", index + 1).expect("write");
        }
        workflow.push('\n');
        if hosted_only {
            writeln!(
                workflow,
                "        if: {}",
                StepCondition::HostedRunner.wrapped()
            )
            .expect("write");
        }
        context(workflow);
        if command.contains('\n') {
            workflow.push_str("        run: |\n");
            for line in command.lines() {
                workflow.push_str("          ");
                workflow.push_str(line);
                workflow.push('\n');
            }
            workflow.push('\n');
        } else {
            writeln!(workflow, "        run: {command}\n").expect("write");
        }
    }
}
