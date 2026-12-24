//! Static, versioned logical runner catalog and dual-path rendering helpers for
//! `[ci].runner_profile = "canix-k8s-v1"`.
//!
//! Generation never probes workstation state; every runner label, runner group,
//! repository variable gate, and security invariant comes from the static
//! catalog constants declared in this module.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use anyhow::{Result, bail};

use super::{
    Platform, ResolvedRunner, StepCondition, push_action_uses, push_github_input_transport,
    shell_word, yaml_double_quote,
};
use crate::config::{K8sConsolidation, RunnerProfile};

/// Logical runner tiers in the `canix-k8s-v1` catalog.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum K8sRunnerTier {
    /// Trusted Linux `x86_64` CPU qualification pool.
    CpuV1,
    /// Trusted Linux `x86_64` KVM NixOS VM test pool.
    KvmV1,
    /// Optional disposable tainted public pool for untrusted PR/fork events.
    PublicV1,
}

/// Static logical runner definition in the versioned `canix-k8s-v1` catalog.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct K8sRunnerSpec {
    pub tier: K8sRunnerTier,
    pub label: &'static str,
    pub runner_group: &'static str,
    pub enable_var: &'static str,
    pub trusted: bool,
    pub requires_kvm: bool,
    pub supports_tier_manifest: bool,
}

/// Trusted CPU qualification runner specification.
pub const CANIX_K8S_CPU_V1: K8sRunnerSpec = K8sRunnerSpec {
    tier: K8sRunnerTier::CpuV1,
    label: "canix-k8s-cpu-v1",
    runner_group: "canix-k8s-trusted",
    enable_var: "CANIX_K8S_CPU_V1_ENABLED",
    trusted: true,
    requires_kvm: false,
    supports_tier_manifest: true,
};

/// Trusted KVM NixOS VM test runner specification.
pub const CANIX_K8S_KVM_V1: K8sRunnerSpec = K8sRunnerSpec {
    tier: K8sRunnerTier::KvmV1,
    label: "canix-k8s-kvm-v1",
    runner_group: "canix-k8s-kvm",
    enable_var: "CANIX_K8S_KVM_V1_ENABLED",
    trusted: true,
    requires_kvm: true,
    supports_tier_manifest: true,
};

/// Disposable tainted public runner specification (default disabled).
pub const CANIX_K8S_PUBLIC_V1: K8sRunnerSpec = K8sRunnerSpec {
    tier: K8sRunnerTier::PublicV1,
    label: "canix-k8s-public-v1",
    runner_group: "canix-k8s-public",
    enable_var: "CANIX_K8S_PUBLIC_V1_ENABLED",
    trusted: false,
    requires_kvm: false,
    supports_tier_manifest: true,
};

/// Complete static `canix-k8s-v1` logical runner catalog.
pub const CANIX_K8S_V1_CATALOG: [K8sRunnerSpec; 3] =
    [CANIX_K8S_CPU_V1, CANIX_K8S_KVM_V1, CANIX_K8S_PUBLIC_V1];

/// Runtime tier manifest inspected on ARC self-hosted runners to distinguish
/// `generic-baseline` (`NIX_REMOTE=local`, `sandbox=false`) from
/// `userns-nix-sandbox` (pod-local `nix-daemon`, `sandbox=true`).
pub const RUNNER_TIER_MANIFEST_PATH: &str = "/run/canix/runner-tier.json";

/// Standard GitHub-hosted `x86_64` Ubuntu fallback runner labels accepted in
/// migrated `canix-k8s-v1` lanes.
pub const ALLOWED_HOSTED_UBUNTU_FALLBACKS: &[&str] =
    &["ubuntu-latest", "ubuntu-24.04", "ubuntu-22.04"];

/// Default hosted Ubuntu `x86_64` fallback when `[ci].runner` is omitted.
pub const DEFAULT_HOSTED_UBUNTU_FALLBACK: &str = "ubuntu-latest";

// Missing metadata must not compare equal to false via Actions' loose equality.
macro_rules! trusted_event {
    () => {
        "toJSON(github.event.repository.fork) == 'false' && github.ref_protected && (github.event_name == 'push' || github.event_name == 'workflow_dispatch')"
    };
}
/// Exact trusted-event predicate for `canix-k8s-v1` routing and publication.
pub const TRUSTED_EVENT_PREDICATE: &str = trusted_event!();
pub(super) const TRUSTED_CACHE_GUARD: &str = concat!("(", trusted_event!(), ") && ");
pub(super) const NAR_PUBLISH_PREDICATE: &str = concat!(
    "runner.environment == 'self-hosted' && steps.canix-k8s-preflight.outputs.sandbox == 'true' && (",
    trusted_event!(),
    ")"
);

/// Exact `concurrency.group` expression emitted for `canix-k8s-v1` workflows.
/// Shared with `projects_update::github` admission so renderer and updater
/// cannot drift apart.
pub const K8S_CONCURRENCY_GROUP: &str = "${{ github.workflow_ref }}-${{ github.event_name }}-${{ github.event.pull_request.head.repo.full_name || github.repository }}-${{ (github.event_name == 'push' && github.ref_protected) && github.sha || (github.ref_type == 'tag' && github.ref || format('refs/heads/{0}', github.event.pull_request.head.ref || github.ref_name)) }}";

/// Exact `concurrency.cancel-in-progress` expression emitted for `canix-k8s-v1`
/// workflows: cancels superseded PR runs only, never protected `push` runs.
pub const K8S_CONCURRENCY_CANCEL_IN_PROGRESS: &str = "${{ github.event_name == 'pull_request' }}";

/// Whether a repository variable name is one of the static `canix-k8s-v1`
/// opt-in runner pool toggle variables (which safely default to hosted fallback
/// when unset).
pub fn is_k8s_catalog_enable_var(name: &str) -> bool {
    CANIX_K8S_V1_CATALOG
        .iter()
        .any(|spec| spec.enable_var == name)
}

/// If `expr` is one of the exact static `canix-k8s-v1` catalog `runs-on`
/// expressions, return its validated hosted Ubuntu fallback label together
/// with the static catalog runner specs it can route to.
/// Any non-catalog or arbitrary `${{ ... }}` expression returns `None` so
/// admission fails closed.
pub fn parse_k8s_runs_on_specs(expr: &str) -> Option<(&'static str, Vec<K8sRunnerSpec>)> {
    let trimmed = expr.trim();
    for &fallback in ALLOWED_HOSTED_UBUNTU_FALLBACKS {
        if trimmed == cpu_runs_on_expr(fallback, false, false) {
            return Some((fallback, vec![CANIX_K8S_CPU_V1]));
        }
        if trimmed == cpu_runs_on_expr(fallback, true, false) {
            return Some((fallback, vec![CANIX_K8S_CPU_V1, CANIX_K8S_PUBLIC_V1]));
        }
        if trimmed == kvm_runs_on_expr(fallback) {
            return Some((fallback, vec![CANIX_K8S_KVM_V1]));
        }
    }
    None
}

/// If `expr` is one of the exact static `canix-k8s-v1` catalog `runs-on`
/// expressions, return its validated hosted Ubuntu fallback label.
/// Any non-catalog or arbitrary `${{ ... }}` expression returns `None` so
/// admission fails closed.
pub fn parse_k8s_runs_on_hosted_fallback(expr: &str) -> Option<&'static str> {
    parse_k8s_runs_on_specs(expr).map(|(fallback, _)| fallback)
}

/// Active `canix-k8s-v1` profile context passed into CI renderers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct K8sProfileContext {
    pub profile: RunnerProfile,
    pub consolidation: K8sConsolidation,
    pub allow_public_k8s_pool: bool,
}

impl K8sProfileContext {
    pub const fn new(
        profile: RunnerProfile,
        consolidation: K8sConsolidation,
        allow_public_k8s_pool: bool,
    ) -> Self {
        Self {
            profile,
            consolidation,
            allow_public_k8s_pool,
        }
    }
}

/// Look up a static logical runner specification by tier.
pub const fn catalog_spec(tier: K8sRunnerTier) -> K8sRunnerSpec {
    match tier {
        K8sRunnerTier::CpuV1 => CANIX_K8S_CPU_V1,
        K8sRunnerTier::KvmV1 => CANIX_K8S_KVM_V1,
        K8sRunnerTier::PublicV1 => CANIX_K8S_PUBLIC_V1,
    }
}

/// Whether a runner label is an allowed GitHub-hosted `x86_64` Ubuntu fallback.
pub fn is_hosted_ubuntu_x86_64_fallback(label: &str) -> bool {
    ALLOWED_HOSTED_UBUNTU_FALLBACKS.contains(&label)
}

/// Whether `label` matches GitHub's published hosted runner image naming
/// scheme (e.g. `ubuntu-24.04`, `ubuntu-24.04-arm`, `macos-15`, `windows-latest`).
pub fn is_github_hosted_runner_label(label: &str) -> bool {
    let mut parts = label.split('-');
    let (Some(os), Some(version)) = (parts.next(), parts.next()) else {
        return false;
    };
    let suffix = parts.next();
    matches!(os, "ubuntu" | "macos" | "windows")
        && (version == "latest"
            || (!version.is_empty()
                && version
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || byte == b'.')))
        && suffix.is_none_or(|suffix| matches!(suffix, "arm" | "intel" | "large" | "xlarge"))
        && parts.next().is_none()
}

/// Whether a runner label collides with a `canix-k8s-v1` catalog label or
/// manual `self-hosted` override.
pub fn is_reserved_k8s_or_self_hosted_label(label: &str) -> bool {
    label.eq_ignore_ascii_case("self-hosted")
        || label.starts_with("canix-k8s-")
        || CANIX_K8S_V1_CATALOG
            .iter()
            .any(|spec| spec.label.eq_ignore_ascii_case(label))
}

/// Return the validated hosted Ubuntu `x86_64` fallback label from a resolved
/// runner, defaulting to [`DEFAULT_HOSTED_UBUNTU_FALLBACK`].
pub fn hosted_ubuntu_fallback(runner: &ResolvedRunner) -> &'static str {
    if runner.labels.len() == 1 {
        for &allowed in ALLOWED_HOSTED_UBUNTU_FALLBACKS {
            if runner.labels[0] == allowed {
                return allowed;
            }
        }
    }
    DEFAULT_HOSTED_UBUNTU_FALLBACK
}

/// Return the validated hosted Ubuntu fallback for a single configured label.
pub fn hosted_ubuntu_fallback_for_label(label: &str) -> Result<&'static str> {
    for &allowed in ALLOWED_HOSTED_UBUNTU_FALLBACKS {
        if label == allowed {
            return Ok(allowed);
        }
    }
    bail!(
        "conflicting manual Linux runner override `{label}` cannot be combined with [ci].runner_profile = \"canix-k8s-v1\"; omit it or use a standard hosted x86_64 Ubuntu fallback ({})",
        ALLOWED_HOSTED_UBUNTU_FALLBACKS.join(", ")
    )
}

/// Validate that no manual Linux runner overrides conflict with migrated
/// `canix-k8s-v1` lanes while allowing native macOS, Windows, and unsupported
/// Linux architecture legs (`aarch64-linux`) to keep their hosted runners.
pub fn validate_manual_runner_overrides(
    runner: Option<&str>,
    nix_system_runners: &BTreeMap<String, String>,
    nix_build_system_runners: &BTreeMap<String, String>,
) -> Result<()> {
    if let Some(label) = runner {
        hosted_ubuntu_fallback_for_label(label)?;
    }
    for (table_name, map) in [
        ("[ci].nix_system_runners", nix_system_runners),
        ("[ci.nix_build].system_runners", nix_build_system_runners),
    ] {
        for (system, label) in map {
            if is_reserved_k8s_or_self_hosted_label(label) {
                bail!(
                    "{table_name}.{system}: manual runner `{label}` conflicts with [ci].runner_profile = \"canix-k8s-v1\"; logical ARC runner labels are managed by the profile catalog"
                );
            }
            if system == "x86_64-linux" {
                if !is_hosted_ubuntu_x86_64_fallback(label) {
                    bail!(
                        "{table_name}.x86_64-linux: conflicting manual Linux runner override `{label}` in migrated lane under [ci].runner_profile = \"canix-k8s-v1\"; use a standard hosted x86_64 Ubuntu fallback ({})",
                        ALLOWED_HOSTED_UBUNTU_FALLBACKS.join(", ")
                    );
                }
            } else if !is_github_hosted_runner_label(label) {
                bail!(
                    "{table_name}.{system}: non-hosted manual runner override `{label}` cannot be combined with [ci].runner_profile = \"canix-k8s-v1\"; non-x86_64-linux legs must use standard GitHub-hosted runner labels"
                );
            }
        }
    }
    Ok(())
}

/// Deterministic `runs-on` expression for a Linux `x86_64` CPU qualification job.
///
/// Built strictly from static catalog constants with zero event-payload string
/// interpolation:
/// - Protected `push` / `workflow_dispatch` routes to `canix-k8s-cpu-v1` when
///   `vars.CANIX_K8S_CPU_V1_ENABLED == 'true'`, otherwise hosted Ubuntu.
/// - Untrusted `pull_request` / fork / non-protected events stay on hosted
///   Ubuntu by default, and route to `canix-k8s-public-v1` ONLY when
///   `allow_public_k8s_pool == true`, `!job_has_secrets`, and
///   `vars.CANIX_K8S_PUBLIC_V1_ENABLED == 'true'`.
pub fn cpu_runs_on_expr(
    hosted_fallback: &str,
    allow_public_k8s_pool: bool,
    job_has_secrets: bool,
) -> String {
    let fallback =
        hosted_ubuntu_fallback_for_label(hosted_fallback).unwrap_or(DEFAULT_HOSTED_UBUNTU_FALLBACK);
    let cpu = CANIX_K8S_CPU_V1;
    if allow_public_k8s_pool && !job_has_secrets {
        let public = CANIX_K8S_PUBLIC_V1;
        format!(
            "${{{{ (({TRUSTED_EVENT_PREDICATE}) && vars.{cpu_var} == 'true') && '{cpu_label}' || ((!({TRUSTED_EVENT_PREDICATE}) && vars.{pub_var} == 'true') && '{pub_label}' || '{fallback}') }}}}",
            cpu_var = cpu.enable_var,
            cpu_label = cpu.label,
            pub_var = public.enable_var,
            pub_label = public.label,
        )
    } else {
        format!(
            "${{{{ (({TRUSTED_EVENT_PREDICATE}) && vars.{cpu_var} == 'true') && '{cpu_label}' || '{fallback}' }}}}",
            cpu_var = cpu.enable_var,
            cpu_label = cpu.label,
        )
    }
}

/// Deterministic `runs-on` expression for a Linux `x86_64` KVM VM test job.
///
/// Untrusted events NEVER enter `canix-k8s-kvm-v1` or `canix-k8s-public-v1`;
/// they always fall back to hosted Ubuntu before dispatch.
pub fn kvm_runs_on_expr(hosted_fallback: &str) -> String {
    let fallback =
        hosted_ubuntu_fallback_for_label(hosted_fallback).unwrap_or(DEFAULT_HOSTED_UBUNTU_FALLBACK);
    let kvm = CANIX_K8S_KVM_V1;
    format!(
        "${{{{ (({TRUSTED_EVENT_PREDICATE}) && vars.{kvm_var} == 'true') && '{kvm_label}' || '{fallback}' }}}}",
        kvm_var = kvm.enable_var,
        kvm_label = kvm.label,
    )
}

/// Deterministic `runs-on` value for a system-qualified Nix leg.
/// Only `x86_64-linux` migrates to `canix-k8s-v1`; native macOS, Windows, and
/// unsupported Linux architectures (`aarch64-linux`, etc.) remain on their
/// existing hosted runners verbatim.
pub fn system_leg_runs_on(
    system: &str,
    configured_runner: &str,
    kvm: bool,
    allow_public_k8s_pool: bool,
    job_has_secrets: bool,
) -> String {
    if system != "x86_64-linux" {
        return configured_runner.to_owned();
    }
    if kvm {
        kvm_runs_on_expr(configured_runner)
    } else {
        cpu_runs_on_expr(configured_runner, allow_public_k8s_pool, job_has_secrets)
    }
}

/// Strip the `#` flake prefix and optional `^output` selector to inspect the
/// canonical flake attribute path.
fn installable_attr_path(installable: &str) -> &str {
    let after_hash = installable
        .split_once('#')
        .map_or(installable, |(_, attr)| attr);
    after_hash
        .split_once('^')
        .map_or(after_hash, |(attr, _)| attr)
}

/// Classify whether a Nix installable is a NixOS VM test requiring KVM.
///
/// Recognizes explicit `[ci.nix_build].kvm_installables` as well as exact
/// NixOS VM test paths (`nixosTests.*`, `nixos-tests/*`, VM check derivations
/// in `amc`, `bekiper`, `intercom`, `nix-provenance`, `canix-toolbelt`, and
/// `nixpkgs-review-gha`).
pub fn is_kvm_installable(installable: &str, explicit_kvm: &[String]) -> bool {
    if explicit_kvm.iter().any(|entry| entry == installable) {
        return true;
    }
    let attr = installable_attr_path(installable);
    let lower = attr.to_ascii_lowercase();
    if lower.starts_with("nixostests.")
        || lower.starts_with("nixos-tests.")
        || lower.starts_with("nixos-tests/")
        || lower.contains(".nixostests.")
        || lower.contains(".nixos-tests.")
        || lower.contains(".nixos-tests/")
        || lower.contains("/nixos-tests/")
    {
        return true;
    }
    let leaf = lower
        .rsplit(['.', '/'])
        .next()
        .unwrap_or(lower.as_str())
        .trim_matches('"');
    if leaf.ends_with("-eval")
        || leaf.ends_with("_eval")
        || leaf.ends_with("-policy")
        || leaf.ends_with("_policy")
        || leaf.ends_with("-unit")
        || leaf.ends_with("_unit")
        || leaf.ends_with("-fmt")
        || leaf.ends_with("_fmt")
    {
        return false;
    }
    matches!(
        leaf,
        "direct-network-transitions"
            | "direnv-runtime"
            | "resumable-operator-runtime"
            | "harbor-db-compat-runtime"
            | "public-edge"
            | "cloud-host-install-bios"
            | "cloud-host-install-uefi"
            | "dev-agent-isolation-scope"
            | "dev-oom-guard-protection"
    ) || leaf.contains("vmtest")
        || leaf.contains("vm-test")
        || leaf.contains("vm_test")
        || leaf.contains("nixos-test")
        || leaf.contains("nixos_test")
        || leaf.ends_with("-vm")
        || leaf.ends_with("_vm")
        || leaf.starts_with("vm-")
        || leaf.starts_with("vm_")
        || leaf.ends_with("-systemd")
        || leaf.ends_with("_systemd")
}

/// Only classify installable arguments to `nix build`, not a VM name in
/// a message, script path or an evaluation-only command.
pub(super) fn builds_kvm_installable(command: &str, explicit_kvm: &[String]) -> bool {
    command.split([';', '|', '&', '\n']).any(|segment| {
        let mut words = shlex::Shlex::new(segment);
        let Some(program) = words.find(|word| !word.contains('=')) else {
            return false;
        };
        (program == "nix" || program.ends_with("/nix"))
            && words.next().as_deref() == Some("build")
            && words.any(|word| word.contains('#') && is_kvm_installable(&word, explicit_kvm))
    })
}

/// Classify whether a Nix installable is a daemonless Nix OCI image output
/// (`pkgs.dockerTools` in `SynDB`, `nexus`, `em_recon`, `canix-toolbelt`, etc.).
///
/// Check derivations (`checks.*`, `nixosTests.*`) are excluded so revision or
/// inspection checks are not misclassified as container image tarballs.
pub fn is_oci_installable(installable: &str, explicit_oci: &[String]) -> bool {
    if explicit_oci.iter().any(|entry| entry == installable) {
        return true;
    }
    let attr = installable_attr_path(installable);
    let lower = attr.to_ascii_lowercase();
    if lower.starts_with("checks.") || lower.starts_with("nixostests.") {
        return false;
    }
    if lower.starts_with("ociimages.") || lower.starts_with("dockerimages.") {
        return true;
    }
    let leaf = lower
        .rsplit(['.', '/'])
        .next()
        .unwrap_or(lower.as_str())
        .trim_matches('"');
    leaf.starts_with("oci-")
        || leaf.starts_with("oci_")
        || leaf.ends_with("-oci")
        || leaf.ends_with("_oci")
        || leaf.contains("oci-image")
        || leaf.contains("oci_image")
        || leaf.contains("ociimage")
        || leaf.contains("docker-image")
        || leaf.contains("docker_image")
        || leaf.contains("dockerimage")
}

/// Whether a command relies on legacy Docker daemon / Dockerfile / `services:`
/// infrastructure that must remain on hosted runners until converted to
/// daemonless `dockerTools` + `skopeo`.
pub fn is_legacy_docker_command(command: &str) -> bool {
    const DOCKER_DAEMON_SUBCOMMANDS: &[&str] = &[
        "build",
        "buildx",
        "commit",
        "compose",
        "container",
        "cp",
        "create",
        "exec",
        "export",
        "image",
        "images",
        "import",
        "info",
        "inspect",
        "kill",
        "load",
        "login",
        "logout",
        "logs",
        "manifest",
        "network",
        "ps",
        "pull",
        "push",
        "restart",
        "rm",
        "rmi",
        "run",
        "save",
        "start",
        "stop",
        "system",
        "tag",
        "volume",
        "wait",
    ];
    let lower = command.to_ascii_lowercase();
    if lower.contains("/var/run/docker.sock")
        || lower.contains("docker-compose")
        || lower.contains("dockerfile")
    {
        return true;
    }
    for segment in lower.split(['\n', ';', '|', '&']) {
        let tokens: Vec<&str> = segment
            .split_whitespace()
            .map(|t| t.trim_matches(|c| matches!(c, '"' | '\'' | '(' | ')' | '`')))
            .filter(|t| !t.is_empty())
            .collect();
        for (idx, &tok) in tokens.iter().enumerate() {
            if tok == "docker" || tok.ends_with("/docker") {
                let mut j = idx + 1;
                while j < tokens.len() && tokens[j].starts_with('-') {
                    let flag = tokens[j];
                    j += 1;
                    if matches!(
                        flag,
                        "-h" | "--host" | "-c" | "--context" | "--config" | "-l" | "--log-level"
                    ) && j < tokens.len()
                    {
                        j += 1;
                    }
                }
                if let Some(&subcmd) = tokens.get(j)
                    && DOCKER_DAEMON_SUBCOMMANDS.contains(&subcmd)
                {
                    return true;
                }
            }
        }
    }
    false
}

/// Whether an `extra_setup` command is a hosted-runner-only workaround
/// (OS disk-deletion hacks, `sudo`, or explicit `github-hosted` checks) that
/// must be skipped on ARC (`runner.environment == 'self-hosted'`) while
/// remaining unchanged on hosted fallback.
pub fn is_hosted_only_extra_setup(command: &str) -> bool {
    let lower = command.to_ascii_lowercase();
    if lower.contains("/usr/local/lib/android")
        || lower.contains("/usr/share/dotnet")
        || lower.contains("/opt/ghc")
        || lower.contains("/opt/hostedtoolcache")
        || lower.contains("free-disk-space")
        || lower.contains("= github-hosted")
        || lower.contains("== github-hosted")
        || lower.contains("=\"github-hosted\"")
        || lower.contains("='github-hosted'")
    {
        return true;
    }
    command
        .split(|ch: char| ch.is_whitespace() || matches!(ch, ';' | '&' | '|' | '(' | ')' | '`'))
        .any(|token| token == "sudo" || token == "/usr/bin/sudo")
}

/// Whether an `extra_env` entry is a hosted 2-core `CARGO_BUILD_JOBS` clamp
/// (`"1"` or `"2"`) that should be skipped on ARC self-hosted runners while
/// staying active on hosted fallback.
pub fn is_hosted_cargo_jobs_clamp(key: &str, value: &str) -> bool {
    key == "CARGO_BUILD_JOBS" && matches!(value.trim(), "1" | "2")
}

/// Partition `extra_env` pairs into `(remaining_env, hosted_jobs_clamp)` so
/// ARC runners execute unclamped while hosted fallback restores the exact
/// 2-core clamp via [`push_hosted_cargo_jobs_clamp_step`].
pub fn partition_hosted_cargo_jobs_clamp(
    env: &[(String, String)],
) -> (Vec<(String, String)>, Option<String>) {
    let mut clamp = None;
    let remaining = env
        .iter()
        .filter_map(|(k, v)| {
            if is_hosted_cargo_jobs_clamp(k, v) {
                clamp = Some(v.clone());
                None
            } else {
                Some((k.clone(), v.clone()))
            }
        })
        .collect();
    (remaining, clamp)
}

/// Map variant of [`partition_hosted_cargo_jobs_clamp`] for `NixBuildConfig::extra_env`.
pub fn partition_hosted_cargo_jobs_clamp_map(
    env: &BTreeMap<String, String>,
) -> (BTreeMap<String, String>, Option<String>) {
    let mut clamp = None;
    let remaining = env
        .iter()
        .filter_map(|(k, v)| {
            if is_hosted_cargo_jobs_clamp(k, v) {
                clamp = Some(v.clone());
                None
            } else {
                Some((k.clone(), v.clone()))
            }
        })
        .collect();
    (remaining, clamp)
}

/// Whether a project's CI configuration indicates that primary `nix flake check`
/// realization requires KVM (either `[ci.nix_build].kvm = true` or any declared
/// KVM VM installable in `[ci].nix_builds`).
pub fn config_requires_primary_kvm(ci: &crate::config::CiConfig) -> bool {
    ci.nix_build.kvm
        || ci
            .nix_builds
            .iter()
            .any(|inst| is_kvm_installable(inst, &ci.nix_build.kvm_installables))
}

/// Extract every static GitHub Actions secret name referenced via `secrets.NAME`,
/// `secrets['NAME']`, or `secrets["NAME"]`. Fail closed when an expression
/// accesses the whole context or a computed name.
pub fn extract_secret_references(content: &str) -> Result<BTreeSet<String>> {
    let is_word = |ch: char| ch.is_ascii_alphanumeric() || ch == '_';
    let mut names = BTreeSet::new();
    for (start, _) in content.match_indices(['s', 'S']) {
        let Some(token) = content[start..].get(.."secrets".len()) else {
            continue;
        };
        if !token.eq_ignore_ascii_case("secrets") {
            continue;
        }
        let prev_ok = content[..start]
            .chars()
            .next_back()
            .is_none_or(|ch| !is_word(ch) && ch != '.');
        if !prev_ok {
            continue;
        }
        let rest = &content[start + token.len()..];
        if rest.starts_with(is_word) {
            continue;
        }
        let rest = rest.trim_start();
        if let Some(after_dot) = rest.strip_prefix('.') {
            let after_dot = after_dot.trim_start();
            let end = after_dot.find(|ch| !is_word(ch)).unwrap_or(after_dot.len());
            let name = &after_dot[..end];
            if name.is_empty() {
                bail!("non-literal `secrets` property is not permitted under canix-k8s-v1");
            }
            names.insert(name.to_owned());
        } else if let Some(after_bracket) = rest.strip_prefix('[') {
            let trimmed = after_bracket.trim_start();
            let quote = trimmed.chars().next().filter(|&c| c == '\'' || c == '"');
            let parsed = quote.and_then(|q| {
                let inner = &trimmed[q.len_utf8()..];
                let (key, tail) = inner.split_once(q)?;
                tail.trim_start().starts_with(']').then_some(key)
            });
            match parsed {
                Some(name) if !name.is_empty() => {
                    names.insert(name.to_owned());
                }
                _ => {
                    bail!(
                        "dynamic or non-literal `secrets[...]` reference is not permitted under [ci].runner_profile = \"canix-k8s-v1\""
                    );
                }
            }
        } else if rest.starts_with("}}")
            || rest.starts_with([')', ']', ',', '!', '=', '&', '|', '<', '>'])
                && (content[..start].trim_end().ends_with('(') || content[..start].contains("${{"))
        {
            bail!("whole `secrets` context is not permitted under canix-k8s-v1");
        }
    }
    Ok(names)
}

/// Detect static, dynamic and whole-context secret references, failing closed.
pub fn text_references_secrets(text: &str) -> bool {
    match extract_secret_references(text) {
        Ok(names) => !names.is_empty(),
        Err(_) => true,
    }
}

/// Whether an `extra_env` map or gate env references any GitHub Actions secret.
pub fn env_references_secrets(env: &[(String, String)]) -> bool {
    env.iter().any(|(_, value)| text_references_secrets(value))
}

/// Emit `canix-k8s-v1` concurrency policy: cancel superseded PR runs only,
/// never cancelling receipt-producing protected `push` runs.
pub fn push_k8s_concurrency(workflow: &mut String) {
    writeln!(
        workflow,
        "concurrency:\n  group: {K8S_CONCURRENCY_GROUP}\n  cancel-in-progress: {K8S_CONCURRENCY_CANCEL_IN_PROGRESS}\n"
    )
    .expect("write");
}

/// Bind every profile qualification job to the same revision as Nix receipts.
pub fn push_k8s_checkout_step(workflow: &mut String, version: &str) {
    super::push_source_head_checkout_with_version(workflow, version);
}

/// Emit the fast ARC self-hosted image preflight step
/// (`if: ${{ runner.environment == 'self-hosted' }}`).
///
/// Verifies:
/// - non-root UID
/// - seeded `/nix/store` and `/nix/var/nix/db/db.sqlite`
/// - preinstalled `nix`, `attic`, `sccache`, `skopeo`
/// - `/run/canix/runner-tier.json` to switch cleanly between:
///   - `generic-baseline`: `NIX_REMOTE=local`, `sandbox = false` (advisory)
///   - `userns-nix-sandbox`: pod-local `nix-daemon`, `sandbox = true`
///     (enabling quarantined NAR output emission for `canix-k8s-nar-publisher`)
pub fn push_arc_preflight_step(
    workflow: &mut String,
    substituters: &[String],
    trusted_public_keys: &[String],
) {
    write!(
        workflow,
        "      - name: ARC image preflight\n        id: canix-k8s-preflight\n        if: {}\n        shell: bash\n",
        StepCondition::SelfHostedRunner.wrapped()
    )
    .expect("write");
    if !substituters.is_empty() || !trusted_public_keys.is_empty() {
        workflow.push_str("        env:\n          SIMIT_K8S_NIX_CACHE_CONFIG: |\n");
        if !substituters.is_empty() {
            writeln!(
                workflow,
                "            substituters = {}",
                substituters.join(" ")
            )
            .expect("write");
        }
        if !trusted_public_keys.is_empty() {
            writeln!(
                workflow,
                "            trusted-public-keys = {}",
                trusted_public_keys.join(" ")
            )
            .expect("write");
        }
    }
    workflow.push_str(
        r#"        run: |
          set -euo pipefail
          if [ "$(id -u)" -eq 0 ]; then
            echo "FATAL: ARC runner must execute as non-root UID" >&2
            exit 1
          fi
          test -d /nix/store || { echo "FATAL: missing seeded /nix/store" >&2; exit 1; }
          test -s /nix/var/nix/db/db.sqlite || { echo "FATAL: missing seeded /nix/var/nix/db/db.sqlite" >&2; exit 1; }
          for bin in nix attic sccache skopeo; do
            command -v "$bin" >/dev/null 2>&1 || { echo "FATAL: missing required ARC binary: $bin" >&2; exit 1; }
          done
          tier_manifest="/run/canix/runner-tier.json"
          test -r "$tier_manifest" || { echo "FATAL: missing $tier_manifest" >&2; exit 1; }
          tier=""
          sandbox=""
          if command -v jq >/dev/null 2>&1; then
            tier="$(jq -r '.tier // .execution_tier // empty' "$tier_manifest")"
            sandbox="$(jq -r 'if has("sandbox") then (.sandbox | tostring) elif has("sandboxed") then (.sandboxed | tostring) else empty end' "$tier_manifest")"
          else
            compact="$(tr -d '\n\r\t ' < "$tier_manifest")"
            case "$compact" in
              *'"tier":"userns-nix-sandbox"'*|*'"execution_tier":"userns-nix-sandbox"'*) tier="userns-nix-sandbox" ;;
              *'"tier":"generic-baseline"'*|*'"execution_tier":"generic-baseline"'*) tier="generic-baseline" ;;
            esac
            case "$compact" in
              *'"sandbox":true'*|*'"sandboxed":true'*) sandbox="true" ;;
              *'"sandbox":false'*|*'"sandboxed":false'*) sandbox="false" ;;
            esac
          fi
          case "$tier" in
            userns-nix-sandbox)
              sandbox="${sandbox:-true}"
              if [ "$sandbox" != "true" ]; then
                echo "FATAL: userns-nix-sandbox tier requires sandbox=true" >&2
                exit 1
              fi
              daemon_sock="${NIX_DAEMON_SOCKET_PATH:-/nix/var/nix/daemon-socket/socket}"
              test -S "$daemon_sock" || { echo "FATAL: missing pod-local nix-daemon socket: $daemon_sock" >&2; exit 1; }
              case "${NIX_REMOTE:-}" in
                daemon|unix://*) nix_remote="$NIX_REMOTE" ;;
                *) nix_remote="daemon" ;;
              esac
              nix_sandbox_cfg="sandbox = true"
              nar_list="$RUNNER_TEMP/canix-k8s-nar-outputs.txt"
              (umask 077; : > "$nar_list")
              printf '%s\n' "CANIX_K8S_NAR_PUBLISHER_ENABLED=true" "CANIX_K8S_NAR_OUTPUT_LIST=$nar_list" >> "$GITHUB_ENV"
              ;;
            generic-baseline)
              sandbox="${sandbox:-false}"
              if [ "$sandbox" != "false" ]; then
                echo "FATAL: generic-baseline tier conflicts with sandbox=$sandbox" >&2
                exit 1
              fi
              nix_remote="local"
              nix_sandbox_cfg="sandbox = false"
              printf '%s\n' "CANIX_K8S_NAR_PUBLISHER_ENABLED=false" >> "$GITHUB_ENV"
              ;;
            *)
              echo "FATAL: unrecognized ARC runner tier in $tier_manifest: ${tier:-<empty>}" >&2
              exit 1
              ;;
          esac
          printf '%s\n' "tier=$tier" "sandbox=$sandbox" >> "$GITHUB_OUTPUT"
          printf '%s\n' "CANIX_K8S_RUNNER_TIER=$tier" "CANIX_K8S_NIX_SANDBOX=$sandbox" "NIX_REMOTE=$nix_remote" >> "$GITHUB_ENV"
          nix_cfg="$(printf '%s\n%s\n%s\n%s\n' "${NIX_CONFIG:-}" "experimental-features = nix-command flakes" "$nix_sandbox_cfg" "${SIMIT_K8S_NIX_CACHE_CONFIG:-}" | awk 'NF')"
          delimiter=SIMIT_K8S_NIX_CFG
          while printf '%s\n' "$nix_cfg" | grep -Fx "$delimiter" >/dev/null; do
            delimiter="${delimiter}_"
          done
          printf '%s\n' "NIX_CONFIG<<$delimiter" "$nix_cfg" "$delimiter" >> "$GITHUB_ENV"

"#,
    );
}

/// Emit dual-path Nix setup for `canix-k8s-v1`:
/// - On ARC (`runner.environment == 'self-hosted'`): fast image preflight,
///   skipping `cachix/install-nix-action`.
/// - On hosted fallback (`runner.environment != 'self-hosted'`): existing
///   `Install Nix` step unchanged.
/// - On both: `Configure GitHub input transport` (no `sudo`).
pub fn push_k8s_nix_setup_steps(
    workflow: &mut String,
    substituters: &[String],
    trusted_public_keys: &[String],
    nix_setup: Option<&crate::config::NixSetupActionRef>,
) {
    push_arc_preflight_step(workflow, substituters, trusted_public_keys);
    write!(
        workflow,
        "      - name: Install Nix\n        if: {}\n        uses: {}",
        StepCondition::HostedRunner.wrapped(),
        super::github_nix_setup_action_ref(nix_setup)
    )
    .expect("write");
    if !substituters.is_empty() || !trusted_public_keys.is_empty() {
        workflow.push_str(
            "\n        with:\n          extra_nix_config: |\n            experimental-features = nix-command flakes\n",
        );
        if !substituters.is_empty() {
            writeln!(
                workflow,
                "            substituters = {}",
                substituters.join(" ")
            )
            .expect("write");
        }
        if !trusted_public_keys.is_empty() {
            writeln!(
                workflow,
                "            trusted-public-keys = {}",
                trusted_public_keys.join(" ")
            )
            .expect("write");
        }
        workflow.push('\n');
    } else {
        workflow.push_str("\n\n");
    }
    push_github_input_transport(workflow);
}

/// Emit hosted-only `CARGO_BUILD_JOBS` clamp so ARC runners run unclamped while
/// hosted fallback keeps the exact 2-core clamp.
pub fn push_hosted_cargo_jobs_clamp_step(workflow: &mut String, jobs: &str) {
    write!(
        workflow,
        "      - name: Apply hosted Cargo parallelism clamp\n        if: {}\n        run: printf '%s\\n' 'CARGO_BUILD_JOBS={}' >> \"$GITHUB_ENV\"\n\n",
        StepCondition::HostedRunner.wrapped(),
        jobs.trim()
    )
    .expect("write");
}

/// Emit dual-path KVM capability verification for `canix-k8s-v1`.
///
/// - On ARC (`runner.environment == 'self-hosted'`): asserts unprivileged R/W
///   `/dev/kvm` WITHOUT `sudo chmod`, failing hard if `/dev/kvm` disappears
///   after scheduling onto `canix-k8s-kvm-v1`.
/// - On hosted fallback (`runner.environment != 'self-hosted'`): preserves the
///   exact hosted KVM step (`sudo chmod a+rw /dev/kvm`).
pub fn push_k8s_kvm_steps(workflow: &mut String, native_runners: bool, matrix_kvm_gated: bool) {
    write!(
        workflow,
        "      - name: Verify ARC KVM capability\n        if: {}\n",
        StepCondition::SelfHostedRunner.wrapped()
    )
    .expect("write");
    if native_runners || matrix_kvm_gated {
        workflow.push_str("        env:\n");
        if native_runners {
            workflow.push_str("          SIMIT_NIX_SYSTEM: ${{ matrix.system }}\n");
        }
        if matrix_kvm_gated {
            workflow.push_str("          SIMIT_NIX_KVM: ${{ matrix.kvm }}\n");
        }
    }
    workflow.push_str("        run: |\n          set -euo pipefail\n");
    if matrix_kvm_gated {
        workflow.push_str("          [ \"${SIMIT_NIX_KVM:-false}\" = \"true\" ] || exit 0\n");
    }
    if native_runners {
        workflow.push_str("          [ \"$SIMIT_NIX_SYSTEM\" = x86_64-linux ] || exit 0\n");
    }
    workflow.push_str(
        "          test -c /dev/kvm || { echo \"FATAL: scheduled on canix-k8s-kvm-v1 without /dev/kvm\" >&2; exit 1; }\n          test -r /dev/kvm && test -w /dev/kvm || { echo \"FATAL: /dev/kvm is not unprivileged R/W on canix-k8s-kvm-v1\" >&2; exit 1; }\n\n",
    );

    write!(
        workflow,
        "      - name: Enable hosted KVM\n        if: {}\n",
        StepCondition::HostedRunner.wrapped()
    )
    .expect("write");
    if native_runners || matrix_kvm_gated {
        workflow.push_str("        env:\n");
        if native_runners {
            workflow.push_str("          SIMIT_NIX_SYSTEM: ${{ matrix.system }}\n");
        }
        if matrix_kvm_gated {
            workflow.push_str("          SIMIT_NIX_KVM: ${{ matrix.kvm }}\n");
        }
    }
    workflow.push_str("        run: |\n");
    if matrix_kvm_gated {
        workflow.push_str("          [ \"${SIMIT_NIX_KVM:-false}\" = \"true\" ] || exit 0\n");
    }
    if native_runners {
        workflow.push_str("          [ \"$SIMIT_NIX_SYSTEM\" = x86_64-linux ] || exit 0\n");
    }
    workflow.push_str(
        "          test \"${RUNNER_ENVIRONMENT:-}\" = github-hosted\n          test -c /dev/kvm\n          sudo chmod a+rw /dev/kvm\n          test -r /dev/kvm && test -w /dev/kvm\n\n",
    );
}

/// Emit the quarantined NAR output list step for the external
/// `canix-k8s-nar-publisher`, active ONLY on protected self-hosted runs whose
/// preflight verified `userns-nix-sandbox` (`sandbox == true`).
///
/// Qualification pods never hold Attic or Garage write tokens; they write a
/// validated list of `/nix/store/...` output paths and upload it as a read-only
/// artifact for external promotion.
pub fn push_quarantined_nar_output_step(
    workflow: &mut String,
    artifact_suffix: &str,
    from_nix_build_results: bool,
) {
    write!(
        workflow,
        "      - name: Emit quarantined NAR output list\n        if: {}\n        shell: bash\n        run: |\n          set -euo pipefail\n          test \"${{CANIX_K8S_RUNNER_TIER:-}}\" = \"userns-nix-sandbox\" || {{ echo \"FATAL: NAR quarantine requires userns-nix-sandbox\" >&2; exit 1; }}\n          test \"${{CANIX_K8S_NIX_SANDBOX:-false}}\" = \"true\" || {{ echo \"FATAL: NAR quarantine requires sandbox=true\" >&2; exit 1; }}\n          nar_dir=\"$RUNNER_TEMP/canix-k8s-nar-quarantine\"\n          mkdir -p \"$nar_dir\"\n          nar_list=\"$nar_dir/nar-outputs.txt\"\n          : > \"$nar_list\"\n",
        StepCondition::SelfHostedSandboxedProtectedNarPublisher.wrapped()
    )
    .expect("write");
    if from_nix_build_results {
        workflow.push_str(
            r#"          if [ -n "${SIMIT_NIX_BUILD_RESULTS:-}" ] && [ -d "$SIMIT_NIX_BUILD_RESULTS" ]; then
            find "$SIMIT_NIX_BUILD_RESULTS" -name '*.json' -type f -print0 | while IFS= read -r -d '' file; do
              grep -oE '/nix/store/[0-9a-z]{32}-[A-Za-z0-9+._?=-]+' "$file" || true
            done >> "$nar_list"
          fi
"#,
        );
    }
    workflow.push_str(
        r#"          if [ -n "${CANIX_K8S_NAR_OUTPUT_LIST:-}" ] && [ -f "$CANIX_K8S_NAR_OUTPUT_LIST" ]; then
            grep -E '^/nix/store/[0-9a-z]{32}-[A-Za-z0-9+._?=-]+$' "$CANIX_K8S_NAR_OUTPUT_LIST" >> "$nar_list" || true
          fi
          LC_ALL=C sort -u -o "$nar_list" "$nar_list"
          printf '{"schema":"canix.k8s-nar-quarantine.v1","tier":"userns-nix-sandbox","sandbox":true,"revision":"%s","publisher":"canix-k8s-nar-publisher"}\n' "$(git rev-parse HEAD)" > "$nar_dir/manifest.json"
"#,
    );
    write!(
        workflow,
        "      - name: Upload quarantined NAR output list\n        if: {}\n",
        StepCondition::SelfHostedSandboxedProtectedNarPublisher.wrapped()
    )
    .expect("write");
    push_action_uses(
        workflow,
        Platform::Github,
        None,
        "upload-artifact",
        "v7.0.2",
        "v4.6.2",
    );
    write!(
        workflow,
        "        with:\n          name: canix-k8s-nar-outputs-{artifact_suffix}\n          retention-days: 7\n          if-no-files-found: error\n          path: ${{{{ runner.temp }}}}/canix-k8s-nar-quarantine\n\n"
    )
    .expect("write");
}

/// Emit daemonless OCI archive realization + `skopeo` digest inspection (and
/// optional protected-event `skopeo copy` publish) for `pkgs.dockerTools`
/// outputs without Docker-in-Docker or `/var/run/docker.sock`.
pub fn push_daemonless_oci_steps(
    workflow: &mut String,
    oci_installables: &[String],
    publish_registry: Option<&str>,
    matrix_single_installable: bool,
) {
    if oci_installables.is_empty() {
        return;
    }
    workflow.push_str(
        "      - name: Inspect daemonless OCI archive digests (skopeo)\n        shell: bash\n",
    );
    if matrix_single_installable {
        workflow.push_str("        env:\n          INSTALLABLE: ${{ matrix.installable }}\n");
    }
    workflow.push_str(
        r#"        run: |
          set -euo pipefail
          skopeo_cmd() {
            if command -v skopeo >/dev/null 2>&1; then
              skopeo "$@"
            else
              nix shell --no-update-lock-file nixpkgs#skopeo -c skopeo "$@"
            fi
          }
          oci_dir="$RUNNER_TEMP/canix-k8s-oci"
          mkdir -p "$oci_dir"
          inspect_oci_installable() {
            local inst="$1"
            local out_path
            out_path="$(nix build --no-link --no-update-lock-file --print-out-paths "$inst")"
            if [ -n "${CANIX_K8S_NAR_OUTPUT_LIST:-}" ] && [ "${CANIX_K8S_NIX_SANDBOX:-false}" = "true" ]; then
              printf '%s\n' "$out_path" >> "$CANIX_K8S_NAR_OUTPUT_LIST"
            fi
            local archive="$out_path"
            if [ -x "$out_path" ] && [ ! -d "$out_path" ]; then
              archive="$oci_dir/$(basename "$out_path").tar"
              "$out_path" > "$archive"
            fi
            local transport="docker-archive:$archive"
            if [ -d "$archive" ] && [ -f "$archive/oci-layout" ]; then
              transport="oci:$archive"
            fi
            local digest
            digest="$(skopeo_cmd inspect --raw "$transport" | sha256sum | awk '{print "sha256:" $1}')"
            printf '%s\t%s\t%s\n' "$inst" "$out_path" "$digest" >> "$oci_dir/digests.tsv"
            local staging="$oci_dir/verified-$(printf '%s' "$inst" | sha256sum | cut -c1-12)"
            rm -rf "$staging"
            if [ -r /etc/containers/policy.json ]; then
              skopeo_cmd copy "$transport" "oci:$staging:verified"
            else
              local policy="$oci_dir/local-verify-policy.json"
              printf '{"default":[{"type":"insecureAcceptAnything"}]}\n' > "$policy"
              skopeo_cmd copy --policy "$policy" "$transport" "oci:$staging:verified"
            fi
          }
"#,
    );
    if matrix_single_installable {
        workflow.push_str("          case \"$INSTALLABLE\" in\n");
        for inst in oci_installables {
            writeln!(
                workflow,
                "            {}) inspect_oci_installable \"$INSTALLABLE\" ;;",
                shell_word(inst)
            )
            .expect("write");
        }
        workflow.push_str("            *) ;;\n          esac\n\n");
    } else {
        for inst in oci_installables {
            writeln!(
                workflow,
                "          inspect_oci_installable {}",
                shell_word(inst)
            )
            .expect("write");
        }
        workflow.push('\n');
    }

    if let Some(registry) = publish_registry {
        write!(
            workflow,
            "      - name: Publish daemonless OCI archive (skopeo copy)\n        if: {}\n        shell: bash\n        env:\n          CANIX_OCI_REGISTRY: \"{}\"\n",
            StepCondition::ProtectedEvent.wrapped(),
            yaml_double_quote(registry)
        )
        .expect("write");
        if matrix_single_installable {
            workflow.push_str("          INSTALLABLE: ${{ matrix.installable }}\n");
        }
        workflow.push_str(
            r#"        run: |
          set -euo pipefail
          skopeo_cmd() {
            if command -v skopeo >/dev/null 2>&1; then
              skopeo "$@"
            else
              nix shell --no-update-lock-file nixpkgs#skopeo -c skopeo "$@"
            fi
          }
          oci_dir="$RUNNER_TEMP/canix-k8s-oci"
          mkdir -p "$oci_dir"
          publish_oci_installable() {
            local inst="$1"
            local out_path
            out_path="$(nix build --no-link --no-update-lock-file --print-out-paths "$inst")"
            local archive="$out_path"
            if [ -x "$out_path" ] && [ ! -d "$out_path" ]; then
              archive="$oci_dir/$(basename "$out_path").tar"
              test -f "$archive" || "$out_path" > "$archive"
            fi
            local transport="docker-archive:$archive"
            if [ -d "$archive" ] && [ -f "$archive/oci-layout" ]; then
              transport="oci:$archive"
            fi
            local attr="${inst#*#}"
            attr="${attr%%^*}"
            local name="${attr##*.}"
            name="${name//\"/}"
            if [ -r /etc/containers/policy.json ]; then
              skopeo_cmd copy --digestfile "$oci_dir/${name}.digest" "$transport" "docker://${CANIX_OCI_REGISTRY}/${name}:${GITHUB_SHA}"
            else
              local policy="$oci_dir/local-verify-policy.json"
              printf '{"default":[{"type":"insecureAcceptAnything"}]}\n' > "$policy"
              skopeo_cmd copy --policy "$policy" --digestfile "$oci_dir/${name}.digest" "$transport" "docker://${CANIX_OCI_REGISTRY}/${name}:${GITHUB_SHA}"
            fi
          }
"#,
        );
        if matrix_single_installable {
            workflow.push_str("          case \"$INSTALLABLE\" in\n");
            for inst in oci_installables {
                writeln!(
                    workflow,
                    "            {}) publish_oci_installable \"$INSTALLABLE\" ;;",
                    shell_word(inst)
                )
                .expect("write");
            }
            workflow.push_str("            *) ;;\n          esac\n\n");
        } else {
            for inst in oci_installables {
                writeln!(
                    workflow,
                    "          publish_oci_installable {}",
                    shell_word(inst)
                )
                .expect("write");
            }
            workflow.push('\n');
        }
    }
}

/// Emit daemonless OCI archive inspection/publishing steps scoped per Nix
/// build group (`$SIMIT_NIX_GROUP`), so only groups that own OCI outputs run
/// `skopeo` steps.
pub fn push_daemonless_oci_steps_for_groups(
    workflow: &mut String,
    group_oci_installables: &BTreeMap<String, Vec<String>>,
    publish_registry: Option<&str>,
) {
    if group_oci_installables.is_empty() {
        return;
    }
    workflow.push_str(
        "      - name: Inspect daemonless OCI archive digests (skopeo)\n        shell: bash\n        env:\n          SIMIT_NIX_GROUP: ${{ matrix.group }}\n",
    );
    workflow.push_str(
        r#"        run: |
          set -euo pipefail
          skopeo_cmd() {
            if command -v skopeo >/dev/null 2>&1; then
              skopeo "$@"
            else
              nix shell --no-update-lock-file nixpkgs#skopeo -c skopeo "$@"
            fi
          }
          oci_dir="$RUNNER_TEMP/canix-k8s-oci"
          mkdir -p "$oci_dir"
          inspect_oci_installable() {
            local inst="$1"
            local out_path
            out_path="$(nix build --no-link --no-update-lock-file --print-out-paths "$inst")"
            if [ -n "${CANIX_K8S_NAR_OUTPUT_LIST:-}" ] && [ "${CANIX_K8S_NIX_SANDBOX:-false}" = "true" ]; then
              printf '%s\n' "$out_path" >> "$CANIX_K8S_NAR_OUTPUT_LIST"
            fi
            local archive="$out_path"
            if [ -x "$out_path" ] && [ ! -d "$out_path" ]; then
              archive="$oci_dir/$(basename "$out_path").tar"
              "$out_path" > "$archive"
            fi
            local transport="docker-archive:$archive"
            if [ -d "$archive" ] && [ -f "$archive/oci-layout" ]; then
              transport="oci:$archive"
            fi
            local digest
            digest="$(skopeo_cmd inspect --raw "$transport" | sha256sum | awk '{print "sha256:" $1}')"
            printf '%s\t%s\t%s\n' "$inst" "$out_path" "$digest" >> "$oci_dir/digests.tsv"
            local staging="$oci_dir/verified-$(printf '%s' "$inst" | sha256sum | cut -c1-12)"
            rm -rf "$staging"
            if [ -r /etc/containers/policy.json ]; then
              skopeo_cmd copy "$transport" "oci:$staging:verified"
            else
              local policy="$oci_dir/local-verify-policy.json"
              printf '{"default":[{"type":"insecureAcceptAnything"}]}\n' > "$policy"
              skopeo_cmd copy --policy "$policy" "$transport" "oci:$staging:verified"
            fi
          }
          case "$SIMIT_NIX_GROUP" in
"#,
    );
    for (group, installables) in group_oci_installables {
        writeln!(workflow, "            {})", shell_word(group)).expect("write");
        for inst in installables {
            writeln!(
                workflow,
                "              inspect_oci_installable {}",
                shell_word(inst)
            )
            .expect("write");
        }
        workflow.push_str("              ;;\n");
    }
    workflow.push_str("            *) ;;\n          esac\n\n");

    if let Some(registry) = publish_registry {
        write!(
            workflow,
            "      - name: Publish daemonless OCI archive (skopeo copy)\n        if: {}\n        shell: bash\n        env:\n          SIMIT_NIX_GROUP: ${{{{ matrix.group }}}}\n          CANIX_OCI_REGISTRY: \"{}\"\n",
            StepCondition::ProtectedEvent.wrapped(),
            yaml_double_quote(registry)
        )
        .expect("write");
        workflow.push_str(
            r#"        run: |
          set -euo pipefail
          skopeo_cmd() {
            if command -v skopeo >/dev/null 2>&1; then
              skopeo "$@"
            else
              nix shell --no-update-lock-file nixpkgs#skopeo -c skopeo "$@"
            fi
          }
          oci_dir="$RUNNER_TEMP/canix-k8s-oci"
          mkdir -p "$oci_dir"
          publish_oci_installable() {
            local inst="$1"
            local out_path
            out_path="$(nix build --no-link --no-update-lock-file --print-out-paths "$inst")"
            local archive="$out_path"
            if [ -x "$out_path" ] && [ ! -d "$out_path" ]; then
              archive="$oci_dir/$(basename "$out_path").tar"
              test -f "$archive" || "$out_path" > "$archive"
            fi
            local transport="docker-archive:$archive"
            if [ -d "$archive" ] && [ -f "$archive/oci-layout" ]; then
              transport="oci:$archive"
            fi
            local attr="${inst#*#}"
            attr="${attr%%^*}"
            local name="${attr##*.}"
            name="${name//\"/}"
            if [ -r /etc/containers/policy.json ]; then
              skopeo_cmd copy --digestfile "$oci_dir/${name}.digest" "$transport" "docker://${CANIX_OCI_REGISTRY}/${name}:${GITHUB_SHA}"
            else
              local policy="$oci_dir/local-verify-policy.json"
              printf '{"default":[{"type":"insecureAcceptAnything"}]}\n' > "$policy"
              skopeo_cmd copy --policy "$policy" --digestfile "$oci_dir/${name}.digest" "$transport" "docker://${CANIX_OCI_REGISTRY}/${name}:${GITHUB_SHA}"
            fi
          }
          case "$SIMIT_NIX_GROUP" in
"#,
        );
        for (group, installables) in group_oci_installables {
            writeln!(workflow, "            {})", shell_word(group)).expect("write");
            for inst in installables {
                writeln!(
                    workflow,
                    "              publish_oci_installable {}",
                    shell_word(inst)
                )
                .expect("write");
            }
            workflow.push_str("              ;;\n");
        }
        workflow.push_str("            *) ;;\n          esac\n\n");
    }
}

/// Static workflow security assertion for generated `canix-k8s-v1` qualification
/// workflows: verifies zero `pull_request_target`, zero `secrets: inherit`,
/// zero `id-token: write`, zero `ATTIC_TOKEN`/`GARAGE_` write tokens, and no
/// `canix-k8s-public-v1` routing unless explicitly enabled.
pub fn validate_qualification_workflow_security(
    workflow_yaml: &str,
    allow_public_k8s_pool: bool,
) -> Result<()> {
    let parsed: serde_yaml::Value = serde_yaml::from_str(workflow_yaml)?;
    if parsed.get("on").is_some_and(|on| {
        on.as_str() == Some("pull_request_target")
            || on.get("pull_request_target").is_some()
            || on
                .as_sequence()
                .is_some_and(|events| events.iter().any(|e| e == "pull_request_target"))
    }) {
        bail!("canix-k8s-v1 qualification workflow must never trigger on pull_request_target");
    }
    if workflow_yaml.contains("secrets: inherit") {
        bail!("canix-k8s-v1 qualification workflow must never use `secrets: inherit`");
    }
    if workflow_yaml.contains("id-token: write") {
        bail!("canix-k8s-v1 qualification workflow must never request `id-token: write`");
    }
    let check_permissions = |perms: &serde_yaml::Value, scope: &str| -> Result<()> {
        if perms.as_str() == Some("write-all") {
            bail!("canix-k8s-v1 qualification {scope} must never request `permissions: write-all`");
        }
        if let Some(map) = perms.as_mapping()
            && map
                .get(serde_yaml::Value::String("id-token".into()))
                .and_then(serde_yaml::Value::as_str)
                == Some("write")
        {
            bail!("canix-k8s-v1 qualification {scope} must never request `id-token: write`");
        }
        Ok(())
    };
    if let Some(perms) = parsed.get("permissions") {
        check_permissions(perms, "workflow")?;
    }
    if !allow_public_k8s_pool && workflow_yaml.contains(CANIX_K8S_PUBLIC_V1.label) {
        bail!(
            "canix-k8s-v1 qualification workflow referenced {} without [ci].allow_public_k8s_pool = true",
            CANIX_K8S_PUBLIC_V1.label
        );
    }
    let all_secret_refs = extract_secret_references(workflow_yaml)?;
    for secret_name in &all_secret_refs {
        let upper = secret_name.to_ascii_uppercase();
        if upper.starts_with("ATTIC_") || upper.starts_with("GARAGE_") {
            bail!("canix-k8s-v1 qualification workflow must never expose secret `{secret_name}`");
        }
    }
    for forbidden in ["ATTIC_TOKEN:", "GARAGE_WRITE_TOKEN:", "GARAGE_SECRET:"] {
        if workflow_yaml.contains(forbidden) {
            bail!("canix-k8s-v1 qualification workflow must never expose `{forbidden}`");
        }
    }
    let validate_runner_value = |value: &str,
                                 allow_matrix_ref: bool,
                                 context: &str|
     -> Result<()> {
        for forbidden in [
            "github.event.pull_request.title",
            "github.event.pull_request.body",
            "github.event.pull_request.head.ref",
            "github.event.head_commit",
            "github.event.issue",
            "github.event.comment",
            "github.event.commits",
            "github.head_ref",
        ] {
            if value.contains(forbidden) {
                bail!(
                    "canix-k8s-v1 {context} expression must not interpolate untrusted event payload field `{forbidden}`"
                );
            }
        }
        if value.contains("${{") {
            let trimmed = value.trim();
            let is_matrix = allow_matrix_ref && trimmed == "${{ matrix.runner }}";
            if !is_matrix && parse_k8s_runs_on_specs(trimmed).is_none() {
                bail!(
                    "canix-k8s-v1 {context} expression `{trimmed}` is not a static catalog runner expression"
                );
            }
        } else if !is_github_hosted_runner_label(value.trim()) {
            bail!("canix-k8s-v1 {context} must use a hosted label or a gated catalog expression");
        }
        Ok(())
    };
    if let Some(jobs) = parsed.get("jobs").and_then(serde_yaml::Value::as_mapping) {
        for (job_key, job_val) in jobs {
            let job_name = job_key.as_str().unwrap_or("<unnamed>");
            if let Some(perms) = job_val.get("permissions") {
                check_permissions(perms, &format!("job `{job_name}`"))?;
            }
            if job_val.get("secrets").and_then(serde_yaml::Value::as_str) == Some("inherit") {
                bail!(
                    "canix-k8s-v1 qualification job `{job_name}` must never use `secrets: inherit`"
                );
            }
            let job_serialized = serde_yaml::to_string(job_val).unwrap_or_default();
            if job_serialized.contains(CANIX_K8S_PUBLIC_V1.label)
                && text_references_secrets(&job_serialized)
            {
                bail!(
                    "canix-k8s-v1 job `{job_name}` routes to {} and must never reference GitHub secrets",
                    CANIX_K8S_PUBLIC_V1.label
                );
            }
            let Some(runs_on) = job_val.get("runs-on") else {
                continue;
            };
            let Some(label) = runs_on.as_str() else {
                bail!("canix-k8s-v1 job `{job_name}` requires a single runner expression");
            };
            validate_runner_value(label, true, &format!("job `{job_name}` runs-on"))?;
            if label.trim() != "${{ matrix.runner }}" {
                continue;
            }
            let matrix = &job_val["strategy"]["matrix"];
            let context = format!("job `{job_name}` matrix.runner");
            let mut found = false;
            for key in ["runner", "include"] {
                let Some(values) = matrix.get(key) else {
                    continue;
                };
                let Some(rows) = values.as_sequence() else {
                    bail!("{context} requires a static matrix");
                };
                for row in rows {
                    let value = if key == "include" {
                        row.get("runner")
                    } else {
                        Some(row)
                    };
                    if let Some(value) = value {
                        let Some(runner) = value.as_str() else {
                            bail!("{context} requires scalar runner labels");
                        };
                        validate_runner_value(runner, false, &context)?;
                        found = true;
                    }
                }
            }
            if !found {
                bail!("{context} has no static runner choices");
            }
        }
    }
    Ok(())
}
