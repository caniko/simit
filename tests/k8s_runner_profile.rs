mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs;
use std::path::Path;

use camino::Utf8PathBuf;
use simit::cargo::{Dependency, Package, Target};
use simit::cli::{CiProvider, Platform, Runtime, WorkspaceStrategy};
use simit::config::{
    CiComponent, CrowCiConfig, K8sConsolidation, NixBuildConfig, ProjectConfig, RequiredGate,
    RunnerProfile,
};
use simit::registry::{self, FeatureStatus};
use simit::render::ci::consolidation::{
    DefaultFeaturesMode, GateCommandKind, WorkspaceAggregateDecision,
    analyze_workspace_aggregate_eligibility, compute_unconsolidated_inventory,
    infer_installable_system, plan_consolidated_nix_groups, plan_consolidated_rust_ci,
    render_consolidated_rust_workflow,
};
use simit::render::ci::k8s_profile::{
    self, CANIX_K8S_CPU_V1, CANIX_K8S_KVM_V1, CANIX_K8S_PUBLIC_V1, CANIX_K8S_V1_CATALOG,
    K8sProfileContext,
};
use simit::render::ci::{self, CiOptions, FilesRequest, OmCiMode, SelfCheckOptions};
use simit::user_config::{ResolvedCiRunners, ResolvedRunner};
use tempfile::TempDir;

fn sample_package(
    name: &str,
    features: BTreeMap<String, Vec<String>>,
    doctest: bool,
    publishable: bool,
    rust_version: Option<&str>,
) -> Package {
    Package {
        id: format!("path+file:///workspace/crates/{name}#{name}@0.1.0"),
        name: name.to_owned(),
        version: "0.1.0".to_owned(),
        edition: Some("2024".to_owned()),
        authors: vec!["Test <test@example.com>".to_owned()],
        license: Some("MIT".to_owned()),
        description: Some(format!("Crate {name}")),
        homepage: None,
        rust_version: rust_version.map(str::to_owned),
        publish: if publishable { None } else { Some(vec![]) },
        features,
        dependencies: Vec::new(),
        targets: vec![Target {
            doctest,
            kind: vec!["lib".to_owned()],
            required_features: Vec::new(),
        }],
        manifest_path: Utf8PathBuf::from(format!("/workspace/crates/{name}/Cargo.toml")),
    }
}

fn default_runners(label: &str) -> ResolvedCiRunners {
    let r = ResolvedRunner {
        name: None,
        labels: vec![label.to_owned()],
    };
    ResolvedCiRunners {
        ci: r.clone(),
        release: r,
        windows: None,
    }
}

fn disabled_self_check() -> SelfCheckOptions<'static> {
    SelfCheckOptions {
        enabled: false,
        release: false,
        runner_override: None,
        windows_runner_override: None,
        packages: &[],
        workspace: false,
    }
}

fn write_workspace_fixture(
    root: &Path,
    crate_count: usize,
    simit_toml: &str,
    with_features_on_even: bool,
    with_doctests_on_first: bool,
) {
    fs::write(root.join("flake.nix"), "{ outputs = _: {}; }\n").expect("write flake.nix");
    fs::write(root.join("simit.toml"), simit_toml).expect("write simit.toml");
    let mut members = String::new();
    for idx in 0..crate_count {
        let name = format!("crate-{idx:02}");
        writeln!(members, "  \"crates/{name}\",").expect("write member");
        let crate_dir = root.join("crates").join(&name);
        fs::create_dir_all(crate_dir.join("src")).expect("create crate dir");
        let features = if with_features_on_even && idx % 2 == 0 {
            "[features]\ndefault = [\"std\"]\nstd = []\nextra = []\n"
        } else {
            ""
        };
        let cargo_toml = format!(
            "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2024\"\nlicense = \"MIT\"\ndescription = \"Fixture crate {name}\"\n{features}"
        );
        fs::write(crate_dir.join("Cargo.toml"), cargo_toml).expect("write member Cargo.toml");
        let lib_rs = if with_doctests_on_first && idx == 0 {
            "/// ```\n/// assert_eq!(1 + 1, 2);\n/// ```\npub fn answer() -> u32 { 42 }\n"
        } else {
            "pub fn answer() -> u32 { 42 }\n"
        };
        fs::write(crate_dir.join("src/lib.rs"), lib_rs).expect("write member lib.rs");
    }
    let root_cargo = format!("[workspace]\nresolver = \"3\"\nmembers = [\n{members}]\n");
    fs::write(root.join("Cargo.toml"), root_cargo).expect("write root Cargo.toml");
    fs::write(root.join("Cargo.lock"), "# minimal lock\nversion = 4\n").expect("write Cargo.lock");
}

#[test]
fn static_runner_catalog_encodes_all_tiers_and_groups() {
    const {
        assert!(CANIX_K8S_V1_CATALOG.len() == 3);
        assert!(CANIX_K8S_CPU_V1.trusted);
        assert!(!CANIX_K8S_CPU_V1.requires_kvm);
        assert!(CANIX_K8S_KVM_V1.trusted);
        assert!(CANIX_K8S_KVM_V1.requires_kvm);
        assert!(!CANIX_K8S_PUBLIC_V1.trusted);
        assert!(!CANIX_K8S_PUBLIC_V1.requires_kvm);
    }
    assert_eq!(CANIX_K8S_CPU_V1.label, "canix-k8s-cpu-v1");
    assert_eq!(CANIX_K8S_CPU_V1.runner_group, "canix-k8s-trusted");
    assert_eq!(CANIX_K8S_CPU_V1.enable_var, "CANIX_K8S_CPU_V1_ENABLED");

    assert_eq!(CANIX_K8S_KVM_V1.label, "canix-k8s-kvm-v1");
    assert_eq!(CANIX_K8S_KVM_V1.runner_group, "canix-k8s-kvm");
    assert_eq!(CANIX_K8S_KVM_V1.enable_var, "CANIX_K8S_KVM_V1_ENABLED");

    assert_eq!(CANIX_K8S_PUBLIC_V1.label, "canix-k8s-public-v1");
    assert_eq!(CANIX_K8S_PUBLIC_V1.runner_group, "canix-k8s-public");
    assert_eq!(
        CANIX_K8S_PUBLIC_V1.enable_var,
        "CANIX_K8S_PUBLIC_V1_ENABLED"
    );
}

#[test]
fn config_validation_enforces_github_nix_and_rejects_conflicting_linux_overrides() {
    // Rejects k8s_consolidation or allow_public_k8s_pool without runner_profile.
    let dir = TempDir::new().expect("tempdir");
    fs::write(
        dir.path().join("simit.toml"),
        "[ci]\nplatform = \"github\"\nprovider = \"actions\"\nruntime = \"nix\"\nk8s_consolidation = \"consolidated\"\n",
    )
    .expect("write");
    let err = ProjectConfig::load(dir.path()).unwrap_err();
    assert!(
        err.to_string().contains("runner_profile"),
        "expected runner_profile error, got: {err:#}"
    );

    fs::write(
        dir.path().join("simit.toml"),
        "[ci]\nplatform = \"github\"\nprovider = \"actions\"\nruntime = \"nix\"\nallow_public_k8s_pool = true\n",
    )
    .expect("write");
    assert!(ProjectConfig::load(dir.path()).is_err());

    // Rejects non-GitHub / non-Actions / non-Nix backends.
    for invalid in [
        "[ci]\nplatform = \"forgejo\"\nprovider = \"actions\"\nruntime = \"nix\"\nrunner_profile = \"canix-k8s-v1\"\n",
        "[ci]\nplatform = \"github\"\nprovider = \"crow\"\nruntime = \"nix\"\nrunner_profile = \"canix-k8s-v1\"\n",
        "[ci]\nplatform = \"github\"\nprovider = \"actions\"\nruntime = \"cargo\"\nrunner_profile = \"canix-k8s-v1\"\n",
    ] {
        fs::write(dir.path().join("simit.toml"), invalid).expect("write");
        assert!(
            ProjectConfig::load(dir.path()).is_err(),
            "expected backend rejection for:\n{invalid}"
        );
    }

    // Rejects conflicting manual Linux overrides in migrated lanes.
    for conflicting in [
        "[ci]\nplatform = \"github\"\nprovider = \"actions\"\nruntime = \"nix\"\nrunner_profile = \"canix-k8s-v1\"\nrunner = \"self-hosted\"\n",
        "[ci]\nplatform = \"github\"\nprovider = \"actions\"\nruntime = \"nix\"\nrunner_profile = \"canix-k8s-v1\"\nrunner = \"canix-k8s-cpu-v1\"\n",
        "[ci]\nplatform = \"github\"\nprovider = \"actions\"\nruntime = \"nix\"\nrunner_profile = \"canix-k8s-v1\"\nrunner = \"ubuntu-24.04-arm\"\n",
        "[ci]\nplatform = \"github\"\nprovider = \"actions\"\nruntime = \"nix\"\nrunner_profile = \"canix-k8s-v1\"\nrunner = \"ubuntu-24.04-large\"\n",
        "[ci]\nplatform = \"github\"\nprovider = \"actions\"\nruntime = \"nix\"\nrunner_profile = \"canix-k8s-v1\"\n[ci.nix_system_runners]\nx86_64-linux = \"self-hosted\"\n",
        "[ci]\nplatform = \"github\"\nprovider = \"actions\"\nruntime = \"nix\"\nrunner_profile = \"canix-k8s-v1\"\nnix_builds = [\".#checks.x86_64-linux.a\"]\n[ci.nix_build.system_runners]\nx86_64-linux = \"custom-linux\"\n",
    ] {
        fs::write(dir.path().join("simit.toml"), conflicting).expect("write");
        let err = ProjectConfig::load(dir.path()).unwrap_err();
        assert!(
            err.to_string().contains("conflicting") || err.to_string().contains("conflicts with"),
            "expected conflict error for {conflicting}, got: {err:#}"
        );
    }

    // Rejects Attic/Garage write token exposure when allow_public_k8s_pool = true.
    fs::write(
        dir.path().join("simit.toml"),
        "[ci]\nplatform = \"github\"\nprovider = \"actions\"\nruntime = \"nix\"\nrunner_profile = \"canix-k8s-v1\"\nallow_public_k8s_pool = true\nrequired_secrets = [\"ATTIC_TOKEN\"]\n",
    )
    .expect("write");
    assert!(ProjectConfig::load(dir.path()).is_err());

    // Accepts hosted Ubuntu fallback + native macOS / aarch64-linux legs.
    fs::write(
        dir.path().join("simit.toml"),
        "[ci]\nplatform = \"github\"\nprovider = \"actions\"\nruntime = \"nix\"\nrunner_profile = \"canix-k8s-v1\"\nwindows_runner = \"windows-2022\"\nnix_builds = [\".#checks.x86_64-linux.a\", \".#checks.aarch64-darwin.a\", \".#checks.aarch64-linux.a\"]\n[ci.nix_build.system_runners]\nx86_64-linux = \"ubuntu-24.04\"\naarch64-darwin = \"macos-15\"\naarch64-linux = \"ubuntu-24.04-arm\"\n",
    )
    .expect("write");
    let cfg = ProjectConfig::load(dir.path()).expect("valid config");
    assert_eq!(cfg.ci.runner_profile, Some(RunnerProfile::CanixK8sV1));
    assert_eq!(
        cfg.ci.effective_k8s_consolidation(),
        K8sConsolidation::PlacementOnly
    );
}

#[test]
fn unset_runner_profile_produces_byte_identical_yaml_and_registry() {
    let dir = TempDir::new().expect("tempdir");
    let simit_toml = r#"[ci]
platform = "github"
provider = "actions"
runtime = "nix"
runner = "ubuntu-24.04"
workspace = true
publish_crates = true
publish_strategy = "members"
"#;
    write_workspace_fixture(dir.path(), 3, simit_toml, true, true);

    let out = common::simit()
        .current_dir(dir.path())
        .args(["init", "ci", "--platform", "github", "--runtime", "nix"])
        .output()
        .expect("run simit init ci");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let ci_00 = fs::read_to_string(dir.path().join(".github/workflows/ci-crate-00.yaml"))
        .expect("read ci-crate-00.yaml");
    assert!(ci_00.contains("runs-on: ubuntu-24.04\n"));
    assert!(!ci_00.contains("canix-k8s-"));
    assert!(!ci_00.contains("ARC image preflight"));
    assert!(!ci_00.contains("runner.environment"));

    // Expected-file registry + YAML syntax audit matches 100% with zero drift.
    let audit = registry::audit_ci(dir.path()).expect("audit_ci");
    assert_eq!(audit.status, FeatureStatus::Managed, "audit: {audit:#?}");
    assert!(audit.changed_files.is_empty(), "changed: {audit:#?}");
    assert!(audit.missing_files.is_empty(), "missing: {audit:#?}");
    assert!(audit.extra_generated_files.is_empty(), "extra: {audit:#?}");
    assert!(audit.findings.is_empty(), "findings: {audit:#?}");
}

#[test]
fn placement_only_preserves_names_dual_path_preflight_and_zero_public_pool_by_default() {
    let pkg = sample_package(
        "alpha",
        BTreeMap::from([("default".to_owned(), vec!["std".to_owned()])]),
        true,
        true,
        None,
    );
    let runners = default_runners("ubuntu-24.04");
    let base_options = CiOptions {
        repository_checks: true,
        package_scoped: true,
        publish_crates: true,
        extra_env: vec![
            ("CARGO_BUILD_JOBS".to_owned(), "2".to_owned()),
            ("RUSTDOCFLAGS".to_owned(), "-D warnings".to_owned()),
        ],
        extra_setup: vec![
            "git submodule update --init vendor/a".to_owned(),
            "sudo rm -rf /usr/local/lib/android /usr/share/dotnet /opt/ghc /opt/hostedtoolcache"
                .to_owned(),
        ],
        ..CiOptions::default()
    };
    let mut k8s_options = base_options.clone();
    k8s_options.runner_profile = Some(RunnerProfile::CanixK8sV1);
    k8s_options.k8s_consolidation = K8sConsolidation::PlacementOnly;

    let before_files = ci::files(FilesRequest {
        provider: CiProvider::Actions,
        platform: Platform::Github,
        crow: &CrowCiConfig::default(),
        runtime: Runtime::Nix,
        package: &pkg,
        file_suffix: Some("alpha"),
        self_check: disabled_self_check(),
        runners: &runners,
        options: base_options,
        step_runners: &BTreeMap::new(),
    })
    .expect("render baseline");

    let after_files = ci::files(FilesRequest {
        provider: CiProvider::Actions,
        platform: Platform::Github,
        crow: &CrowCiConfig::default(),
        runtime: Runtime::Nix,
        package: &pkg,
        file_suffix: Some("alpha"),
        self_check: disabled_self_check(),
        runners: &runners,
        options: k8s_options,
        step_runners: &BTreeMap::new(),
    })
    .expect("render placement-only");

    // Exact same filenames in placement-only mode.
    let before_paths: Vec<_> = before_files.iter().map(|f| &f.relative_path).collect();
    let after_paths: Vec<_> = after_files.iter().map(|f| &f.relative_path).collect();
    assert_eq!(before_paths, after_paths);

    // Publish workflows remain byte-identical!
    for (b, a) in before_files.iter().zip(&after_files) {
        if !b.relative_path.to_string_lossy().contains("/ci-") {
            assert_eq!(
                b.content,
                a.content,
                "publish/release workflow {} drifted under placement-only!",
                b.relative_path.display()
            );
        }
    }

    let ci_yaml = &after_files[0].content;
    // Exact displayed job name preserved.
    assert!(ci_yaml.contains("name: \"alpha / test\""));
    assert!(ci_yaml.contains("permissions:\n  contents: read"));
    assert!(ci_yaml.contains("persist-credentials: false"));
    // Deterministic protected-event runs-on; NO public pool by default.
    assert!(ci_yaml.contains(
        "runs-on: ${{ ((toJSON(github.event.repository.fork) == 'false' && github.ref_protected && (github.event_name == 'push' || github.event_name == 'workflow_dispatch')) && vars.CANIX_K8S_CPU_V1_ENABLED == 'true') && 'canix-k8s-cpu-v1' || 'ubuntu-24.04' }}"
    ));
    assert!(!ci_yaml.contains("canix-k8s-public-v1"));
    assert!(!ci_yaml.contains("CANIX_K8S_PUBLIC_V1_ENABLED"));
    // Dual-path preflight & hosted fallback conditioning.
    assert!(ci_yaml.contains("- name: ARC image preflight"));
    assert!(ci_yaml.contains("if: ${{ runner.environment == 'self-hosted' }}"));
    assert!(ci_yaml.contains("/nix/var/nix/db/db.sqlite"));
    assert!(ci_yaml.contains("for bin in nix attic sccache skopeo;"));
    assert!(ci_yaml.contains("/run/canix/runner-tier.json"));
    assert!(ci_yaml.contains("userns-nix-sandbox)"));
    assert!(ci_yaml.contains("generic-baseline)"));
    assert!(ci_yaml.contains("nix_remote=\"local\""));
    assert!(ci_yaml.contains("sandbox = false"));
    assert!(ci_yaml.contains("sandbox = true"));
    assert!(ci_yaml.contains("canix-k8s-nar-publisher"));
    // Install Nix & disk-deletion hack & 2-core CARGO_BUILD_JOBS clamp are hosted-only.
    assert!(
        ci_yaml.contains(
            "- name: Install Nix\n        if: ${{ runner.environment != 'self-hosted' }}"
        )
    );
    assert!(!ci_yaml.contains("      CARGO_BUILD_JOBS: \"2\""));
    assert!(ci_yaml.contains(
        "- name: Apply hosted Cargo parallelism clamp\n        if: ${{ runner.environment != 'self-hosted' }}"
    ));
    assert!(ci_yaml.contains("RUSTDOCFLAGS: \"-D warnings\""));
    // Portable extra_setup runs on both; sudo disk-deletion runs on hosted only.
    assert!(
        ci_yaml
            .contains("- name: Project setup 1\n        run: git submodule update --init vendor/a")
    );
    assert!(ci_yaml.contains(
        "- name: Project setup 2\n        if: ${{ runner.environment != 'self-hosted' }}\n        run: sudo rm -rf /usr/local/lib/android"
    ));
    // Concurrency cancels superseded PR runs only, never protected pushes.
    assert!(ci_yaml.contains("cancel-in-progress: ${{ github.event_name == 'pull_request' }}"));
    // Valid YAML + security invariants pass.
    k8s_profile::validate_qualification_workflow_security(ci_yaml, false)
        .expect("security invariants");
}

#[test]
fn quarantined_public_pool_is_opt_in_zero_secret_and_never_enters_kvm_or_trusted() {
    let pkg = sample_package("pub-crate", BTreeMap::new(), false, false, None);
    let runners = default_runners("ubuntu-24.04");
    let options = CiOptions {
        runner_profile: Some(RunnerProfile::CanixK8sV1),
        allow_public_k8s_pool: true,
        required_gates: vec![
            RequiredGate {
                secret: None,
                id: "public-safe".to_owned(),
                run: "nix develop -c echo ok".to_owned(),
                runtime: None,
                timeout_minutes: 10,
                env: BTreeMap::new(),
                artifacts: None,
            },
            RequiredGate {
                secret: Some("INTEGRATION_KEY".to_owned()),
                id: "secret-gate".to_owned(),
                run: "nix develop -c echo secret".to_owned(),
                runtime: None,
                timeout_minutes: 10,
                env: BTreeMap::from([(
                    "INTEGRATION_KEY".to_owned(),
                    "${{ secrets.INTEGRATION_KEY }}".to_owned(),
                )]),
                artifacts: None,
            },
            RequiredGate {
                secret: None,
                id: "legacy-docker".to_owned(),
                run: "docker build -f Dockerfile .".to_owned(),
                runtime: None,
                timeout_minutes: 10,
                env: BTreeMap::new(),
                artifacts: None,
            },
        ],
        ..CiOptions::default()
    };

    let files = ci::primary_files(FilesRequest {
        provider: CiProvider::Actions,
        platform: Platform::Github,
        crow: &CrowCiConfig::default(),
        runtime: Runtime::Nix,
        package: &pkg,
        file_suffix: None,
        self_check: disabled_self_check(),
        runners: &runners,
        options,
        step_runners: &BTreeMap::new(),
    })
    .expect("render public-pool CI");
    let yaml = &files[0].content;

    // Main test job allows canix-k8s-public-v1 strictly on UNTRUSTED events when var is true.
    assert!(yaml.contains("(!(toJSON(github.event.repository.fork) == 'false' && github.ref_protected && (github.event_name == 'push' || github.event_name == 'workflow_dispatch')) && vars.CANIX_K8S_PUBLIC_V1_ENABLED == 'true') && 'canix-k8s-public-v1'"));
    // Secret-bearing gate must NEVER route to canix-k8s-public-v1!
    let secret_gate_section = yaml
        .split("  gate-secret-gate:")
        .nth(1)
        .expect("gate-secret-gate section")
        .split("  gate-legacy-docker:")
        .next()
        .expect("before legacy docker");
    assert!(
        !secret_gate_section.contains("canix-k8s-public-v1"),
        "secret-bearing gate must never route to public pool:\n{secret_gate_section}"
    );
    // Legacy Docker gate stays on hosted Ubuntu!
    let docker_gate_section = yaml
        .split("  gate-legacy-docker:")
        .nth(1)
        .expect("gate-legacy-docker section")
        .split("  changes:")
        .next()
        .expect("before changes");
    assert!(docker_gate_section.contains("runs-on: ubuntu-24.04\n"));
    assert!(!docker_gate_section.contains("canix-k8s-"));

    // Quarantined NAR output step is gated strictly on protected + self-hosted + sandbox==true.
    assert!(yaml.contains(
        "runner.environment == 'self-hosted' && steps.canix-k8s-preflight.outputs.sandbox == 'true' && (toJSON(github.event.repository.fork) == 'false' && github.ref_protected && (github.event_name == 'push' || github.event_name == 'workflow_dispatch'))"
    ));
    k8s_profile::validate_qualification_workflow_security(yaml, true).expect("security invariants");
}

#[test]
fn kvm_tier_and_daemonless_oci_route_and_preserve_native_hosted_legs() {
    let installables = vec![
        ".#packages.x86_64-linux.default".to_owned(),
        ".#checks.x86_64-linux.registry-postgresql-systemd".to_owned(),
        ".#nixosTests.x86_64-linux.protected-pool".to_owned(),
        ".#checks.x86_64-linux.nixos-tests/public-edge".to_owned(),
        ".#packages.x86_64-linux.oci-syndb-cli".to_owned(),
        ".#packages.aarch64-darwin.default".to_owned(),
        ".#packages.aarch64-linux.default".to_owned(),
    ];
    let mut base_nix_build = NixBuildConfig {
        kvm: true,
        capture_results: true,
        oci_publish_registry: Some("ghcr.io/caniko".to_owned()),
        ..NixBuildConfig::default()
    };
    base_nix_build
        .system_runners
        .insert("x86_64-linux".to_owned(), "ubuntu-24.04".to_owned());
    base_nix_build
        .system_runners
        .insert("aarch64-darwin".to_owned(), "macos-15".to_owned());
    base_nix_build
        .system_runners
        .insert("aarch64-linux".to_owned(), "ubuntu-24.04-arm".to_owned());

    // Consolidated planning partitions into 1 CPU group per system + 1 isolated KVM group.
    let consolidated =
        plan_consolidated_nix_groups(&installables, &base_nix_build).expect("plan groups");
    assert_eq!(consolidated.max_parallel, Some(1));
    assert!(consolidated.capture_results);
    assert!(consolidated.groups.contains_key("nix-kvm-x86_64-linux"));
    assert!(consolidated.groups.contains_key("nix-cpu-x86_64-linux"));
    assert!(consolidated.groups.contains_key("nix-cpu-aarch64-darwin"));
    assert!(consolidated.groups.contains_key("nix-cpu-aarch64-linux"));

    let kvm_members = &consolidated.groups["nix-kvm-x86_64-linux"];
    assert_eq!(kvm_members.len(), 3);
    assert!(kvm_members.contains(&".#nixosTests.x86_64-linux.protected-pool".to_owned()));
    assert!(kvm_members.contains(&".#checks.x86_64-linux.registry-postgresql-systemd".to_owned()));
    assert!(kvm_members.contains(&".#checks.x86_64-linux.nixos-tests/public-edge".to_owned()));

    let cpu_members = &consolidated.groups["nix-cpu-x86_64-linux"];
    assert_eq!(cpu_members.len(), 2);
    assert!(cpu_members.contains(&".#packages.x86_64-linux.default".to_owned()));
    assert!(cpu_members.contains(&".#packages.x86_64-linux.oci-syndb-cli".to_owned()));

    // Render grouped workflow through full init_ci path with allow_public_k8s_pool = true
    // and verify KVM NEVER routes to canix-k8s-public-v1, asserts /dev/kvm without sudo on ARC,
    // and OCI uses daemonless skopeo without docker.sock.
    let dir = TempDir::new().expect("tempdir");
    fs::write(dir.path().join("flake.nix"), "{ outputs = _: {}; }\n").expect("flake.nix");
    fs::write(
        dir.path().join("simit.toml"),
        r#"[ci]
platform = "github"
provider = "actions"
runtime = "nix"
runner_profile = "canix-k8s-v1"
k8s_consolidation = "consolidated"
allow_public_k8s_pool = true
nix_builds = [
  ".#packages.x86_64-linux.default",
  ".#checks.x86_64-linux.registry-postgresql-systemd",
  ".#nixosTests.x86_64-linux.protected-pool",
  ".#packages.x86_64-linux.oci-syndb-cli",
  ".#packages.aarch64-darwin.default",
  ".#packages.aarch64-linux.default",
]

[ci.nix_build]
only = true
kvm = true
capture_results = true
oci_publish_registry = "ghcr.io/caniko"

[ci.nix_build.system_runners]
x86_64-linux = "ubuntu-24.04"
aarch64-darwin = "macos-15"
aarch64-linux = "ubuntu-24.04-arm"
"#,
    )
    .expect("write simit.toml");

    let out = common::simit()
        .current_dir(dir.path())
        .args(["init", "ci", "--platform", "github", "--runtime", "nix"])
        .output()
        .expect("init ci");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let wf = fs::read_to_string(dir.path().join(".github/workflows/nix-builds.yaml"))
        .expect("read nix-builds.yaml");
    assert!(wf.contains("max-parallel: 1"));
    assert!(wf.contains("fail-fast: false"));
    assert!(
        wf.contains("CANIX_K8S_KVM_V1_ENABLED == 'true') && 'canix-k8s-kvm-v1' || 'ubuntu-24.04'")
    );
    assert!(wf.contains("CANIX_K8S_CPU_V1_ENABLED == 'true') && 'canix-k8s-cpu-v1'"));
    // Native macOS & aarch64-linux preserved on hosted runners!
    assert!(wf.contains("system: \"aarch64-darwin\"\n            runner: \"macos-15\""));
    assert!(wf.contains("system: \"aarch64-linux\"\n            runner: \"ubuntu-24.04-arm\""));
    // ARC KVM asserts unprivileged R/W /dev/kvm without sudo chmod; hosted keeps sudo chmod.
    assert!(wf.contains(
        "- name: Verify ARC KVM capability\n        if: ${{ runner.environment == 'self-hosted' }}"
    ));
    let arc_kvm_block = wf
        .split("- name: Verify ARC KVM capability")
        .nth(1)
        .expect("ARC KVM block")
        .split("- name: Enable hosted KVM")
        .next()
        .expect("before hosted KVM");
    assert!(arc_kvm_block.contains("test -c /dev/kvm"));
    assert!(arc_kvm_block.contains("test -r /dev/kvm && test -w /dev/kvm"));
    assert!(!arc_kvm_block.contains("sudo"));
    assert!(wf.contains(
        "- name: Enable hosted KVM\n        if: ${{ runner.environment != 'self-hosted' }}"
    ));
    // Daemonless OCI via skopeo, zero docker.sock!
    assert!(wf.contains("- name: Inspect daemonless OCI archive digests (skopeo)"));
    assert!(wf.contains("- name: Publish daemonless OCI archive (skopeo copy)"));
    assert!(wf.contains("skopeo_cmd copy"));
    assert!(!wf.contains("/var/run/docker.sock"));
    // Protected push non-cancellation.
    assert!(wf.contains("cancel-in-progress: ${{ github.event_name == 'pull_request' }}"));
    k8s_profile::validate_qualification_workflow_security(&wf, true).expect("security invariants");
}

#[test]
fn gate_inventory_prover_catches_dropped_no_default_features_and_selects_execution_mode() {
    // 1. Uniform feature-free, non-publishable workspace qualifies for --workspace.
    let uniform_pkgs = vec![
        sample_package("u-a", BTreeMap::new(), false, false, None),
        sample_package("u-b", BTreeMap::new(), false, false, None),
    ];
    let uniform_opts = CiOptions {
        runner_profile: Some(RunnerProfile::CanixK8sV1),
        k8s_consolidation: K8sConsolidation::Consolidated,
        all_features: false,
        ..CiOptions::default()
    };
    assert_eq!(
        analyze_workspace_aggregate_eligibility(&uniform_pkgs, &uniform_opts),
        WorkspaceAggregateDecision::WorkspaceAggregate
    );
    let uniform_plan =
        plan_consolidated_rust_ci(&uniform_pkgs, &uniform_opts, false).expect("uniform plan");
    assert!(
        uniform_plan
            .recorded_steps
            .iter()
            .any(|s| s.command.contains("--workspace"))
    );

    // 2. Workspace with default features / doctests / MSRV / dep edges forces single-pod sequential -p.
    let mut pkg_with_feat = sample_package(
        "f-a",
        BTreeMap::from([
            ("default".to_owned(), vec!["std".to_owned()]),
            ("std".to_owned(), vec![]),
        ]),
        true,
        true,
        Some("1.88"),
    );
    pkg_with_feat.dependencies.push(Dependency {
        name: "f-b".to_owned(),
        source: None,
        path: Some(Utf8PathBuf::from("../f-b")),
        kind: None,
        optional: true,
        uses_default_features: false,
        features: Vec::new(),
        target: None,
        rename: None,
        req: Some("0.1.0".to_owned()),
    });
    let pkg_plain = sample_package("f-b", BTreeMap::new(), false, true, Some("1.88"));
    let mixed_pkgs = vec![pkg_with_feat, pkg_plain];
    let mixed_opts = CiOptions {
        runner_profile: Some(RunnerProfile::CanixK8sV1),
        k8s_consolidation: K8sConsolidation::Consolidated,
        with_nextest: true,
        with_msrv: true,
        all_features: false,
        ..CiOptions::default()
    };
    assert!(matches!(
        analyze_workspace_aggregate_eligibility(&mixed_pkgs, &mixed_opts),
        WorkspaceAggregateDecision::SequentialPackages { .. }
    ));
    let plan = plan_consolidated_rust_ci(&mixed_pkgs, &mixed_opts, false).expect("mixed plan");
    assert!(
        plan.recorded_steps
            .iter()
            .any(|s| s.command.contains("-p f-a") && s.command.contains("--no-default-features"))
    );
    assert!(plan.recorded_steps.iter().any(|s| {
        s.command
            .contains("cargo test --doc -p f-a --no-default-features")
    }));

    // 3. Dropping a `-p --no-default-features` gate is caught by GateInventory::verify_equivalent!
    let mut tampered = plan.after_inventory.clone();
    let dropped_count = tampered.gates.len();
    tampered.gates.retain(|g| {
        !(g.package.as_deref() == Some("f-a")
            && g.default_features_mode == DefaultFeaturesMode::NoDefaultFeatures
            && g.command_kind == GateCommandKind::CargoNextest)
    });
    assert!(tampered.gates.len() < dropped_count);
    let diff = plan
        .before_inventory
        .verify_equivalent(&tampered)
        .expect_err("must detect dropped --no-default-features gate");
    assert!(diff.missing_after.iter().any(|g| {
        g.package.as_deref() == Some("f-a")
            && g.default_features_mode == DefaultFeaturesMode::NoDefaultFeatures
            && g.command_kind == GateCommandKind::CargoNextest
    }));
}

#[test]
fn consolidated_48_crate_workspace_collapses_fanout_keeps_publishers_byte_identical_and_matches_registry()
 {
    // 1. First verify init_ci:267 aggregate + member publisher rejection remains completely intact!
    let reject_dir = TempDir::new().expect("tempdir");
    write_workspace_fixture(
        reject_dir.path(),
        2,
        r#"[ci]
platform = "github"
provider = "actions"
runtime = "nix"
workspace = true
workspace_strategy = "aggregate"
publish_crates = true
publish_strategy = "members"
"#,
        true,
        false,
    );
    let reject_out = common::simit()
        .current_dir(reject_dir.path())
        .args(["init", "ci", "--platform", "github", "--runtime", "nix"])
        .output()
        .expect("init ci aggregate rejection");
    assert!(!reject_out.status.success());
    assert!(
        String::from_utf8_lossy(&reject_out.stderr).contains(
            "aggregate workspace CI cannot be combined with crate or platform publishing"
        )
    );

    // 2. Build a 48-crate workspace fixture matching queryfabric/bekiper/nix-provenance shapes
    //    (publish_crates = true, publish_strategy = "members", mixed default features, doctests,
    //    plus mixed CPU + KVM + OCI nix_builds, and legacy Forgejo step_runners cleared on GitHub).
    let base_dir = TempDir::new().expect("base tempdir");
    let cons_dir = TempDir::new().expect("cons tempdir");
    let base_toml = r#"[ci]
platform = "github"
provider = "actions"
runtime = "nix"
runner = "ubuntu-24.04"
workspace = true
with_nextest = true
with_audit = true
with_deny = true
with_docs = true
publish_crates = true
publish_strategy = "members"
all_features = false
nix_builds = [
  ".#packages.x86_64-linux.app",
  ".#checks.x86_64-linux.module-eval",
  ".#checks.x86_64-linux.registry-postgresql-systemd",
  ".#nixosTests.x86_64-linux.tuwunel-private-rooms-vmtest",
  ".#oci-app",
]

[ci.step_runners]
cargo-test = "atlas-nix-trusted"

[ci.nix_build]
kvm = true
capture_results = true
"#;
    let cons_toml = format!(
        "{base_toml}\n"
    )
    .replace(
        "runner = \"ubuntu-24.04\"",
        "runner = \"ubuntu-24.04\"\nrunner_profile = \"canix-k8s-v1\"\nk8s_consolidation = \"consolidated\"",
    );

    write_workspace_fixture(base_dir.path(), 48, base_toml, true, true);
    write_workspace_fixture(cons_dir.path(), 48, &cons_toml, true, true);

    let base_out = common::simit()
        .current_dir(base_dir.path())
        .args(["init", "ci", "--platform", "github", "--runtime", "nix"])
        .output()
        .expect("baseline init ci");
    assert!(
        base_out.status.success(),
        "baseline stderr: {}",
        String::from_utf8_lossy(&base_out.stderr)
    );

    let cons_out = common::simit()
        .current_dir(cons_dir.path())
        .args(["init", "ci", "--platform", "github", "--runtime", "nix"])
        .output()
        .expect("consolidated init ci");
    assert!(
        cons_out.status.success(),
        "consolidated stderr: {}",
        String::from_utf8_lossy(&cons_out.stderr)
    );

    // Verify step_runners clearing for GitHub stayed intact (no atlas-nix-trusted leaked!).
    let ci_yaml = fs::read_to_string(cons_dir.path().join(".github/workflows/ci.yaml"))
        .expect("read consolidated ci.yaml");
    assert!(!ci_yaml.contains("atlas-nix-trusted"));

    // Verify workflow fan-out collapsed from 48 ci-*.yaml files down to 1 ci.yaml!
    let base_ci_count = fs::read_dir(base_dir.path().join(".github/workflows"))
        .expect("read base workflows")
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_string_lossy().starts_with("ci-"))
        .count();
    assert_eq!(base_ci_count, 48);

    let cons_ci_files: Vec<String> = fs::read_dir(cons_dir.path().join(".github/workflows"))
        .expect("read cons workflows")
        .filter_map(Result::ok)
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|name| name == "ci.yaml" || name.starts_with("ci-"))
        .collect();
    assert_eq!(cons_ci_files, vec!["ci.yaml".to_owned()]);

    // Single Linux Rust qualification job executing every crate sequentially + final assertion!
    let parsed_ci: serde_yaml::Value = serde_yaml::from_str(&ci_yaml).expect("valid YAML");
    let jobs = parsed_ci["jobs"].as_mapping().expect("jobs mapping");
    let job_ids: BTreeSet<&str> = jobs.keys().filter_map(serde_yaml::Value::as_str).collect();
    assert_eq!(job_ids, BTreeSet::from(["test", "changes"]));
    assert!(ci_yaml.contains("run_gate 'pkg:crate-00:test-no-default-features'"));
    assert!(ci_yaml.contains("run_gate 'pkg:crate-47:clippy'"));
    assert!(ci_yaml.contains("- name: Assert all consolidated gate outcomes"));

    // Prove EVERY non-qualification workflow (all 48 member publish workflows) is BYTE-IDENTICAL!
    let non_qual_names = |dir: &Path| -> BTreeSet<String> {
        fs::read_dir(dir.join(".github/workflows"))
            .expect("dir")
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|name| {
                name != "ci.yaml" && !name.starts_with("ci-") && name != "nix-builds.yaml"
            })
            .collect()
    };
    let base_non_qual = non_qual_names(base_dir.path());
    let cons_non_qual = non_qual_names(cons_dir.path());
    assert_eq!(base_non_qual, cons_non_qual);
    // 48 publish-crate-* + 48 release-crate-* workflows preserved byte-for-byte.
    assert_eq!(base_non_qual.len(), 96);
    for name in &base_non_qual {
        let base_bytes = fs::read_to_string(base_dir.path().join(".github/workflows").join(name))
            .expect("base publisher");
        let cons_bytes = fs::read_to_string(cons_dir.path().join(".github/workflows").join(name))
            .expect("cons publisher");
        assert_eq!(
            base_bytes, cons_bytes,
            "non-qualification workflow {name} was not byte-identical!"
        );
    }
    // Nix builds bounded to max-parallel: 1 with isolated nix-kvm group and fail-fast: false!
    let nix_wf = fs::read_to_string(cons_dir.path().join(".github/workflows/nix-builds.yaml"))
        .expect("read nix-builds.yaml");
    assert!(nix_wf.contains("max-parallel: 1"));
    assert!(nix_wf.contains("fail-fast: false"));
    assert!(nix_wf.contains("group: \"nix-cpu\""));
    assert!(nix_wf.contains("group: \"nix-kvm\""));
    assert!(nix_wf.contains("cancel-in-progress: ${{ github.event_name == 'pull_request' }}"));

    // `--check --diff` passes cleanly after generation!
    let check_out = common::simit()
        .current_dir(cons_dir.path())
        .args([
            "init",
            "ci",
            "--platform",
            "github",
            "--runtime",
            "nix",
            "--check",
            "--diff",
        ])
        .output()
        .expect("init ci --check");
    assert!(
        check_out.status.success(),
        "check failed: {}",
        String::from_utf8_lossy(&check_out.stderr)
    );

    // Expected-file registry + YAML syntax audit matches 100% with zero drift!
    assert!(cons_dir.path().join(".github/workflows/ci.yaml").is_file());
    assert!(
        cons_dir
            .path()
            .join(".github/workflows/nix-builds.yaml")
            .is_file()
    );
    assert!(
        !cons_dir
            .path()
            .join(".github/workflows/ci-crate-00.yaml")
            .exists()
    );
    let audit = registry::audit_ci(cons_dir.path()).expect("audit_ci");
    assert_eq!(audit.status, FeatureStatus::Managed, "audit: {audit:#?}");
    assert!(audit.changed_files.is_empty(), "changed: {audit:#?}");
    assert!(audit.missing_files.is_empty(), "missing: {audit:#?}");
    assert!(audit.extra_generated_files.is_empty(), "extra: {audit:#?}");
    assert!(audit.findings.is_empty(), "findings: {audit:#?}");
}

#[test]
fn consolidation_edge_cases_single_crate_divergent_deps_om_ci_replace_and_preflight_daemon_override()
 {
    // 1. Single-crate repo with non-empty default features must NOT collapse into
    //    --workspace without --no-default-features!
    let single_default = vec![sample_package(
        "solo",
        BTreeMap::from([
            ("default".to_owned(), vec!["extra".to_owned()]),
            ("extra".to_owned(), vec![]),
        ]),
        true,
        false,
        None,
    )];
    let solo_opts = CiOptions {
        runner_profile: Some(RunnerProfile::CanixK8sV1),
        k8s_consolidation: K8sConsolidation::Consolidated,
        all_features: false,
        ..CiOptions::default()
    };
    assert!(matches!(
        analyze_workspace_aggregate_eligibility(&single_default, &solo_opts),
        WorkspaceAggregateDecision::SequentialPackages { .. }
    ));
    let solo_plan =
        plan_consolidated_rust_ci(&single_default, &solo_opts, false).expect("solo plan");
    assert!(
        solo_plan
            .recorded_steps
            .iter()
            .any(|s| s.gate_id == "pkg:solo:test-no-default-features")
    );

    // 2. Multi-crate workspace where two crates enable DIFFERENT features on a shared
    //    dependency (`serde`) must NOT collapse into `--workspace` (which would unify features).
    let mut dep_a = sample_package("dep-a", BTreeMap::new(), true, false, None);
    dep_a.dependencies.push(Dependency {
        name: "serde".to_owned(),
        source: Some("registry+https://github.com/rust-lang/crates.io-index".to_owned()),
        path: None,
        kind: None,
        optional: false,
        uses_default_features: true,
        features: vec![],
        target: None,
        rename: None,
        req: Some("^1".to_owned()),
    });
    let mut dep_b = sample_package("dep-b", BTreeMap::new(), true, false, None);
    dep_b.dependencies.push(Dependency {
        name: "serde".to_owned(),
        source: Some("registry+https://github.com/rust-lang/crates.io-index".to_owned()),
        path: None,
        kind: None,
        optional: false,
        uses_default_features: true,
        features: vec!["derive".to_owned()],
        target: None,
        rename: None,
        req: Some("^1".to_owned()),
    });
    let div_opts = CiOptions {
        runner_profile: Some(RunnerProfile::CanixK8sV1),
        k8s_consolidation: K8sConsolidation::Consolidated,
        workspace_strategy: WorkspaceStrategy::Aggregate,
        ..CiOptions::default()
    };
    assert!(matches!(
        analyze_workspace_aggregate_eligibility(&[dep_a, dep_b], &div_opts),
        WorkspaceAggregateDecision::SequentialPackages { .. }
    ));

    // 3. `om_ci = Replace` with no docs/msrv has empty recorded_steps and must NOT emit
    //    an empty-expected ledger assertion that would fail at runtime.
    let clean_pkg = vec![sample_package("clean", BTreeMap::new(), true, false, None)];
    let om_opts = CiOptions {
        runner_profile: Some(RunnerProfile::CanixK8sV1),
        k8s_consolidation: K8sConsolidation::Consolidated,
        om_ci: OmCiMode::Replace,
        with_docs: false,
        with_msrv: false,
        workspace_strategy: WorkspaceStrategy::Aggregate,
        ..CiOptions::default()
    };
    let (om_wf, om_plan) = render_consolidated_rust_workflow(
        &clean_pkg,
        SelfCheckOptions {
            enabled: false,
            release: false,
            runner_override: None,
            windows_runner_override: None,
            packages: &[],
            workspace: true,
        },
        &default_runners("ubuntu-latest"),
        &om_opts,
        K8sProfileContext::new(
            RunnerProfile::CanixK8sV1,
            K8sConsolidation::Consolidated,
            false,
        ),
    )
    .expect("om_ci replace consolidated workflow");
    assert!(om_plan.recorded_steps.is_empty());
    assert!(
        !om_wf
            .content
            .contains("Initialize consolidated gate inventory")
    );
    assert!(
        !om_wf
            .content
            .contains("Assert all consolidated gate outcomes")
    );
    // 4. Preflight script overrides container-default NIX_REMOTE=local to daemon on userns-nix-sandbox.
    assert!(
        om_wf
            .content
            .contains("daemon|unix://*) nix_remote=\"$NIX_REMOTE\" ;;")
    );
    assert!(om_wf.content.contains("*) nix_remote=\"daemon\" ;;"));
    // And upload-artifact uses/with have no spurious blank line between them.
    assert!(!om_wf.content.contains("upload-artifact@\n\n        with:"));
}

fn load_project_config_toml(toml: &str) -> anyhow::Result<ProjectConfig> {
    let dir = TempDir::new()?;
    fs::write(dir.path().join("simit.toml"), toml)?;
    ProjectConfig::load(dir.path())
}

#[test]
fn scope1_security_and_classification_regressions() {
    // 1. Bracket-notation & dynamic secret references are rejected in config validation
    //    and in static workflow security validation.
    for bad_env in [
        r#"TOKEN = "${{ secrets['ATTIC_TOKEN'] }}""#,
        r#"TOKEN = "${{ secrets[\"GARAGE_WRITE_TOKEN\"] }}""#,
        r#"TOKEN = "${{ secrets[inputs.secret_name] }}""#,
        r#"TOKEN = "${{ toJSON(secrets) }}""#,
        r#"TOKEN = "${{ format('{0}', toJSON(SeCrEtS )) }}""#,
        r#"TOKEN = "${{ secrets }}""#,
        r#"TOKEN = "${{ SECRETS . ATTIC_TOKEN }}""#,
    ] {
        let cfg_text = format!(
            r#"[ci]
platform = "github"
provider = "actions"
runtime = "nix"
runner_profile = "canix-k8s-v1"
allow_public_k8s_pool = true
extra_env = {{ {bad_env} }}
"#
        );
        assert!(
            load_project_config_toml(&cfg_text).is_err(),
            "expected config rejection for {bad_env}"
        );
    }
    let bracket_public_wf = format!(
        r#"name: CI
on: [push, pull_request]
permissions:
  contents: read
jobs:
  test:
    runs-on: "{}"
    steps:
      - name: Leak bracket secret
        run: echo "${{{{ secrets['CUSTOM_TOKEN'] }}}}"
"#,
        k8s_profile::cpu_runs_on_expr("ubuntu-24.04", true, false)
    );
    assert!(
        k8s_profile::validate_qualification_workflow_security(&bracket_public_wf, true).is_err()
    );
    let whole_context = bracket_public_wf.replace("secrets['CUSTOM_TOKEN']", "toJSON(secrets)");
    assert!(k8s_profile::text_references_secrets(
        "${{ toJSON(secrets) }}"
    ));
    assert!(k8s_profile::text_references_secrets("toJSON( secrets )"));
    assert!(k8s_profile::validate_qualification_workflow_security(&whole_context, true).is_err());
    assert!(!k8s_profile::text_references_secrets(
        "${{ inputs.secrets }}"
    ));

    // 2. Folded YAML `runs-on: >-` with untrusted event payload or non-catalog expr fails closed.
    let folded_payload_wf = r"name: CI
on: [push, pull_request]
permissions:
  contents: read
jobs:
  test:
    runs-on: >-
      ${{ github.event.pull_request.title }}
    steps:
      - run: echo hi
";
    assert!(
        k8s_profile::validate_qualification_workflow_security(folded_payload_wf, false).is_err()
    );

    let non_catalog_expr_wf = r"name: CI
on: [push, pull_request]
permissions:
  contents: read
jobs:
  test:
    runs-on: >-
      ${{ vars.CUSTOM_RUNNER || 'ubuntu-24.04' }}
    steps:
      - run: echo hi
";
    assert!(
        k8s_profile::validate_qualification_workflow_security(non_catalog_expr_wf, false).is_err()
    );
    for job in [
        "runs-on: canix-k8s-cpu-v1",
        "runs-on: [self-hosted, linux]",
        "runs-on: {group: canix-k8s-trusted}",
        "runs-on: ${{ matrix.runner }}\n    strategy: {matrix: {runner: [canix-k8s-kvm-v1]}}",
        "runs-on: ${{ matrix.runner }}\n    strategy: {matrix: {include: [{runner: [self-hosted]}]}}",
        "runs-on: ${{ matrix.runner }}\n    strategy:\n      matrix: ${{ fromJSON(inputs.matrix) }}",
    ] {
        let workflow = format!("on: pull_request\njobs:\n  test:\n    {job}\n");
        assert!(
            k8s_profile::validate_qualification_workflow_security(&workflow, true).is_err(),
            "{job}"
        );
    }
    for event in [
        "pull_request_target",
        "[push, pull_request_target]",
        "{pull_request_target: null}",
    ] {
        let workflow = format!("on: {event}\njobs:\n  test:\n    runs-on: ubuntu-latest\n");
        assert!(k8s_profile::validate_qualification_workflow_security(&workflow, false).is_err());
    }

    // 3. Non-hosted custom labels on non-x86_64-linux systems are rejected; hosted labels pass.
    let bad_arm_cfg = r#"[ci]
platform = "github"
provider = "actions"
runtime = "nix"
runner_profile = "canix-k8s-v1"
[ci.nix_system_runners]
"x86_64-linux" = "ubuntu-24.04"
"aarch64-linux" = "atlas-arm64"
"#;
    assert!(load_project_config_toml(bad_arm_cfg).is_err());
    let ok_hosted_cfg = r#"[ci]
platform = "github"
provider = "actions"
runtime = "nix"
runner_profile = "canix-k8s-v1"
[ci.nix_system_runners]
"x86_64-linux" = "ubuntu-24.04"
"aarch64-linux" = "ubuntu-24.04-arm"
"aarch64-darwin" = "macos-15"
"#;
    assert!(load_project_config_toml(ok_hosted_cfg).is_ok());
    // 4. KVM classification covers real canix-toolbelt VM checks without misclassifying eval/unit/runCommand checks.
    for vm_inst in [
        ".#checks.x86_64-linux.direct-network-transitions",
        ".#checks.x86_64-linux.direnv-runtime",
        ".#checks.x86_64-linux.resumable-operator-runtime",
        ".#checks.x86_64-linux.harbor-db-compat-runtime",
        ".#checks.x86_64-linux.public-edge",
        ".#checks.x86_64-linux.dev-agent-isolation-scope",
        ".#checks.x86_64-linux.dev-oom-guard-protection",
    ] {
        assert!(
            k8s_profile::is_kvm_installable(vm_inst, &[]),
            "expected KVM classification for {vm_inst}"
        );
    }
    for cpu_inst in [
        ".#checks.x86_64-linux.direct-network-eval",
        ".#checks.x86_64-linux.build-train-policy",
        ".#checks.x86_64-linux.roborev-unit",
        ".#checks.x86_64-linux.opencode-jev-runtime",
    ] {
        assert!(
            !k8s_profile::is_kvm_installable(cpu_inst, &[]),
            "unexpected KVM classification for {cpu_inst}"
        );
    }

    // 5. Legacy Docker command detection catches buildx / exec / flags / ps / info without false positives.
    for docker_cmd in [
        "docker buildx build --load .",
        "docker --context prod run alpine true",
        "docker exec ctr id",
        "docker ps -a",
        "docker info",
        "docker pull ghcr.io/example/img:latest",
    ] {
        assert!(
            k8s_profile::is_legacy_docker_command(docker_cmd),
            "expected legacy docker detection for `{docker_cmd}`"
        );
    }
    assert!(!k8s_profile::is_legacy_docker_command(
        "nix build .#ociImages.x86_64-linux.app && skopeo inspect docker-archive:result"
    ));

    // 6. System-qualified ociImages / dockerImages installables pass [ci.nix_build].system_runners validation.
    let oci_sys_cfg = r#"[ci]
platform = "github"
provider = "actions"
runtime = "nix"
runner_profile = "canix-k8s-v1"
nix_builds = [
  ".#ociImages.x86_64-linux.server",
  ".#dockerImages.x86_64-linux.worker",
]
[ci.nix_build.system_runners]
"x86_64-linux" = "ubuntu-24.04"
"#;
    load_project_config_toml(oci_sys_cfg)
        .expect("ociImages and dockerImages must be recognized by system_runners");
}

#[test]
fn scope2_workflow_routing_clamps_and_display_names_regressions() {
    let pkg = sample_package("demo", BTreeMap::new(), true, false, None);
    let runners = default_runners("ubuntu-24.04");

    // 1. Required gate referencing a secret inside `run:` NEVER routes to canix-k8s-public-v1.
    let gate_secret_files = ci::primary_files(FilesRequest {
        provider: CiProvider::Actions,
        platform: Platform::Github,
        crow: &CrowCiConfig::default(),
        runtime: Runtime::Nix,
        package: &pkg,
        file_suffix: None,
        self_check: SelfCheckOptions {
            enabled: false,
            release: false,
            runner_override: None,
            windows_runner_override: None,
            packages: &[],
            workspace: false,
        },
        runners: &runners,
        options: CiOptions {
            runner_profile: Some(RunnerProfile::CanixK8sV1),
            allow_public_k8s_pool: true,
            required_gates: vec![RequiredGate {
                id: "run-secret".to_owned(),
                run: "TOKEN=${{ secrets['API_TOKEN'] }} ./scripts/check.sh".to_owned(),
                timeout_minutes: 15,
                secret: None,
                env: BTreeMap::new(),
                runtime: None,
                artifacts: None,
            }],
            ..CiOptions::default()
        },
        step_runners: &BTreeMap::new(),
    })
    .expect("render gate with secret in run");
    let parsed_gate_wf: serde_yaml::Value =
        serde_yaml::from_str(&gate_secret_files[0].content).expect("yaml");
    let gate_runs_on = parsed_gate_wf["jobs"]["gate-run-secret"]["runs-on"]
        .as_str()
        .expect("runs-on");
    assert!(!gate_runs_on.contains(CANIX_K8S_PUBLIC_V1.label));

    // 2. Primary ci.yaml with k8s_kvm_primary routes `nix flake check` realization to KVM
    //    (both single-job and independent_lanes `realization` lane, NOT `evaluation`/`rust`).
    let kvm_single = ci::primary_files(FilesRequest {
        provider: CiProvider::Actions,
        platform: Platform::Github,
        crow: &CrowCiConfig::default(),
        runtime: Runtime::Nix,
        package: &pkg,
        file_suffix: None,
        self_check: SelfCheckOptions {
            enabled: false,
            release: false,
            runner_override: None,
            windows_runner_override: None,
            packages: &[],
            workspace: false,
        },
        runners: &runners,
        options: CiOptions {
            runner_profile: Some(RunnerProfile::CanixK8sV1),
            k8s_kvm_primary: true,
            nix_flake_check: true,
            extra_env: vec![("CARGO_BUILD_JOBS".to_owned(), "2".to_owned())],
            required_env: vec!["CARGO_BUILD_JOBS".to_owned()],
            ..CiOptions::default()
        },
        step_runners: &BTreeMap::new(),
    })
    .expect("render kvm single-job");
    let kvm_single_content = &kvm_single[0].content;
    assert!(kvm_single_content.contains(CANIX_K8S_KVM_V1.label));
    assert!(kvm_single_content.contains("Verify ARC KVM capability"));
    // Hosted CARGO_BUILD_JOBS clamp step MUST appear BEFORE `Verify required environment`.
    let clamp_pos = kvm_single_content
        .find("Apply hosted Cargo parallelism clamp")
        .expect("clamp step");
    let req_env_pos = kvm_single_content
        .find("Validate required environment")
        .expect("required env step");
    assert!(clamp_pos < req_env_pos);

    let kvm_lanes = ci::primary_files(FilesRequest {
        provider: CiProvider::Actions,
        platform: Platform::Github,
        crow: &CrowCiConfig::default(),
        runtime: Runtime::Nix,
        package: &pkg,
        file_suffix: None,
        self_check: SelfCheckOptions {
            enabled: false,
            release: false,
            runner_override: None,
            windows_runner_override: None,
            packages: &[],
            workspace: false,
        },
        runners: &runners,
        options: CiOptions {
            runner_profile: Some(RunnerProfile::CanixK8sV1),
            independent_lanes: true,
            k8s_kvm_primary: true,
            nix_flake_check: true,
            ..CiOptions::default()
        },
        step_runners: &BTreeMap::new(),
    })
    .expect("render kvm independent lanes");
    let parsed_lanes: serde_yaml::Value =
        serde_yaml::from_str(&kvm_lanes[0].content).expect("yaml");
    assert!(
        parsed_lanes["jobs"]["realization"]["runs-on"]
            .as_str()
            .unwrap()
            .contains(CANIX_K8S_KVM_V1.label)
    );
    assert!(
        parsed_lanes["jobs"]["evaluation"]["runs-on"]
            .as_str()
            .unwrap()
            .contains(CANIX_K8S_CPU_V1.label)
    );
    assert!(
        parsed_lanes["jobs"]["rust"]["runs-on"]
            .as_str()
            .unwrap()
            .contains(CANIX_K8S_CPU_V1.label)
    );

    // 3. Legacy Docker check_command stays on hosted runner in primary ci.yaml.
    let docker_primary = ci::primary_files(FilesRequest {
        provider: CiProvider::Actions,
        platform: Platform::Github,
        crow: &CrowCiConfig::default(),
        runtime: Runtime::Nix,
        package: &pkg,
        file_suffix: None,
        self_check: SelfCheckOptions {
            enabled: false,
            release: false,
            runner_override: None,
            windows_runner_override: None,
            packages: &[],
            workspace: false,
        },
        runners: &runners,
        options: CiOptions {
            runner_profile: Some(RunnerProfile::CanixK8sV1),
            check_command: Some("docker buildx build --load .".to_owned()),
            ..CiOptions::default()
        },
        step_runners: &BTreeMap::new(),
    })
    .expect("render docker primary");
    let parsed_docker: serde_yaml::Value =
        serde_yaml::from_str(&docker_primary[0].content).expect("yaml");
    assert_eq!(
        parsed_docker["jobs"]["test"]["runs-on"].as_str(),
        Some("ubuntu-24.04")
    );
    assert!(!docker_primary[0].content.contains("ARC image preflight"));

    // 4. Multi-system nix_flake_ci preserves displayed job names via display_runner.
    let mut sys_runners = BTreeMap::new();
    sys_runners.insert("x86_64-linux".to_owned(), "ubuntu-24.04".to_owned());
    sys_runners.insert("aarch64-darwin".to_owned(), "macos-15".to_owned());
    let flake_dir = TempDir::new().expect("tempdir");
    fs::write(
        flake_dir.path().join("flake.nix"),
        "{ outputs = _: { checks.x86_64-linux.default = {}; }; }\n",
    )
    .expect("write flake");
    fs::write(
        flake_dir.path().join("simit.toml"),
        r#"[ci]
platform = "github"
provider = "actions"
runtime = "nix"
runner_profile = "canix-k8s-v1"
[ci.nix_system_runners]
"x86_64-linux" = "ubuntu-24.04"
"aarch64-darwin" = "macos-15"
"#,
    )
    .expect("write simit.toml");
    let init_flake = common::simit()
        .current_dir(flake_dir.path())
        .args(["init", "ci", "--platform", "github", "--runtime", "nix"])
        .output()
        .expect("init ci flake");
    assert!(
        init_flake.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&init_flake.stderr)
    );
    let flake_ci = fs::read_to_string(flake_dir.path().join(".github/workflows/ci.yaml"))
        .expect("read flake ci");
    assert!(
        flake_ci.contains("name: flake-check (${{ matrix.system }}, ${{ matrix.display_runner }})")
    );
    assert!(flake_ci.contains("display_runner: ubuntu-24.04"));
    assert!(flake_ci.contains("display_runner: macos-15"));

    // 5. Hosted 2-core CARGO_BUILD_JOBS clamp is stripped from job env in nix-builds matrix
    //    and grouped nix-builds + dependencies jobs under canix-k8s-v1.
    let nb_dir = TempDir::new().expect("tempdir");
    fs::write(
        nb_dir.path().join("flake.nix"),
        "{ outputs = _: { packages.x86_64-linux.app = {}; }; }\n",
    )
    .expect("write flake");
    fs::write(
        nb_dir.path().join("simit.toml"),
        r#"[ci]
platform = "github"
provider = "actions"
runtime = "nix"
runner = "ubuntu-24.04"
runner_profile = "canix-k8s-v1"
nix_builds = [".#packages.x86_64-linux.app"]

[ci.nix_build]
only = true
capture_results = true
check_systems = ["x86_64-linux"]
extra_env = { CARGO_BUILD_JOBS = "2", RUST_LOG = "info" }
required_env = ["CARGO_BUILD_JOBS"]
dependency_installables = [".#packages.x86_64-linux.deps"]
[ci.nix_build.groups]
core = [".#packages.x86_64-linux.app"]
"#,
    )
    .expect("write simit.toml");
    let init_nb = common::simit()
        .current_dir(nb_dir.path())
        .args(["init", "ci", "--platform", "github", "--runtime", "nix"])
        .output()
        .expect("init ci nix-builds");
    assert!(
        init_nb.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&init_nb.stderr)
    );
    let nb_wf = fs::read_to_string(nb_dir.path().join(".github/workflows/nix-builds.yaml"))
        .expect("read nix-builds.yaml");
    assert!(!nb_wf.contains("CARGO_BUILD_JOBS: \"2\""));
    assert!(nb_wf.contains("RUST_LOG: \"info\""));
    // Appears in both `build` and `dependencies` jobs.
    assert_eq!(
        nb_wf
            .matches("Apply hosted Cargo parallelism clamp")
            .count(),
        2
    );
}

#[test]
fn scope3_consolidation_limits_local_ci_explicit_groups_and_preflight_exec_regressions() {
    // 1. Disjoint external deps (reqwest vs serde) reject `--workspace` due to transitive feature unification.
    let mut p1 = sample_package("crate-a", BTreeMap::new(), false, false, None);
    p1.dependencies.push(Dependency {
        name: "reqwest".to_owned(),
        source: Some("registry+https://github.com/rust-lang/crates.io-index".to_owned()),
        path: None,
        kind: None,
        optional: false,
        uses_default_features: true,
        features: Vec::new(),
        target: None,
        rename: None,
        req: Some("^0.12".to_owned()),
    });
    let mut p2 = sample_package("crate-b", BTreeMap::new(), false, false, None);
    p2.dependencies.push(Dependency {
        name: "serde".to_owned(),
        source: Some("registry+https://github.com/rust-lang/crates.io-index".to_owned()),
        path: None,
        kind: None,
        optional: false,
        uses_default_features: true,
        features: Vec::new(),
        target: None,
        rename: None,
        req: Some("^1".to_owned()),
    });
    let base_opts = CiOptions {
        runner_profile: Some(RunnerProfile::CanixK8sV1),
        k8s_consolidation: K8sConsolidation::Consolidated,
        ..CiOptions::default()
    };
    assert!(matches!(
        analyze_workspace_aggregate_eligibility(&[p1.clone(), p2], &base_opts),
        WorkspaceAggregateDecision::SequentialPackages { .. }
    ));

    // 2. Partial workspace selection rejects `--workspace`.
    let partial_opts = CiOptions {
        partial_workspace_selection: true,
        ..base_opts.clone()
    };
    assert!(matches!(
        analyze_workspace_aggregate_eligibility(&[p1], &partial_opts),
        WorkspaceAggregateDecision::SequentialPackages { .. }
    ));

    // 3. Single crate with optional feature (`extra`, no `default`) and `all_features = true`
    //    keeps its `--no-default-features` pass via sequential `-p` mode.
    let opt_feat_pkg = sample_package(
        "opt-feat",
        BTreeMap::from([("extra".to_owned(), vec![])]),
        false,
        true,
        None,
    );
    let all_feat_opts = CiOptions {
        all_features: true,
        ..base_opts
    };
    assert!(matches!(
        analyze_workspace_aggregate_eligibility(
            std::slice::from_ref(&opt_feat_pkg),
            &all_feat_opts
        ),
        WorkspaceAggregateDecision::SequentialPackages { .. }
    ));
    let opt_plan =
        plan_consolidated_rust_ci(&[opt_feat_pkg], &all_feat_opts, false).expect("opt plan");
    assert!(
        opt_plan
            .recorded_steps
            .iter()
            .any(|s| s.command.contains("--no-default-features"))
    );
    // 4. `cargo package` command matches legacy `--allow-dirty --list` semantics!
    assert!(opt_plan.recorded_steps.iter().any(|s| {
        s.command
            .contains("cargo package -p opt-feat --allow-dirty --list")
    }));

    // 5. The 64-crate workspace batches commands below the step limit and
    // omits runner-only publishing from local replay.
    let many_pkgs: Vec<Package> = (0..64)
        .map(|i| {
            sample_package(
                &format!("workspace-member-crate-{i:02}"),
                BTreeMap::from([
                    ("default".to_owned(), vec!["extra".to_owned()]),
                    ("extra".to_owned(), vec![]),
                ]),
                true,
                true,
                Some("1.88"),
            )
        })
        .collect();
    let many_opts = CiOptions {
        runner_profile: Some(RunnerProfile::CanixK8sV1),
        k8s_consolidation: K8sConsolidation::Consolidated,
        with_docs: true,
        with_msrv: true,
        with_nextest: true,
        ..CiOptions::default()
    };
    let (many_wf, _) = render_consolidated_rust_workflow(
        &many_pkgs,
        SelfCheckOptions {
            enabled: false,
            release: false,
            runner_override: None,
            windows_runner_override: None,
            packages: &[],
            workspace: true,
        },
        &default_runners("ubuntu-24.04"),
        &many_opts,
        K8sProfileContext::new(
            RunnerProfile::CanixK8sV1,
            K8sConsolidation::Consolidated,
            false,
        ),
    )
    .expect("64-crate consolidated workflow must succeed within per-step limits");
    assert!(many_wf.content.contains("(batch 1/"));
    let parsed_many: serde_yaml::Value = serde_yaml::from_str(&many_wf.content).expect("yaml");
    for step in parsed_many["jobs"]["test"]["steps"].as_sequence().unwrap() {
        if let Some(run) = step.get("run").and_then(serde_yaml::Value::as_str) {
            assert!(
                run.chars().count() <= 20_000,
                "step exceeded 20,000 chars: {}",
                run.chars().count()
            );
        }
    }
    let local_script = ci::local::local_gate_script(
        std::slice::from_ref(&many_wf),
        &simit::config::CiConfig::default(),
    )
    .expect("local");
    assert!(
        !local_script
            .content
            .contains("Emit quarantined NAR output list")
    );

    // 6. Explicit user [ci.nix_build.groups] are preserved (splitting ONLY a mixed KVM/CPU group).
    let installables = vec![
        ".#packages.x86_64-linux.tuwunel".to_owned(),
        ".#nixosTests.x86_64-linux.tuwunel-vmtest".to_owned(),
        ".#packages.x86_64-linux.clients".to_owned(),
        ".#nixosTests.x86_64-linux.atlas-kernel".to_owned(),
    ];
    let mut explicit_nb = NixBuildConfig {
        capture_results: true,
        ..NixBuildConfig::default()
    };
    explicit_nb.groups.insert(
        "tuwunel".to_owned(),
        vec![
            ".#packages.x86_64-linux.tuwunel".to_owned(),
            ".#nixosTests.x86_64-linux.tuwunel-vmtest".to_owned(),
        ],
    );
    explicit_nb.groups.insert(
        "clients".to_owned(),
        vec![".#packages.x86_64-linux.clients".to_owned()],
    );
    explicit_nb.groups.insert(
        "atlas-kernel".to_owned(),
        vec![".#nixosTests.x86_64-linux.atlas-kernel".to_owned()],
    );
    let planned_groups =
        plan_consolidated_nix_groups(&installables, &explicit_nb).expect("explicit groups");
    assert_eq!(planned_groups.max_parallel, Some(1));
    assert!(planned_groups.capture_results);
    assert!(planned_groups.kvm);
    assert_eq!(
        planned_groups.groups.get("clients"),
        Some(&vec![".#packages.x86_64-linux.clients".to_owned()])
    );
    assert_eq!(
        planned_groups.groups.get("atlas-kernel"),
        Some(&vec![".#nixosTests.x86_64-linux.atlas-kernel".to_owned()])
    );
    assert_eq!(
        planned_groups.groups.get("tuwunel"),
        Some(&vec![".#packages.x86_64-linux.tuwunel".to_owned()])
    );
    assert_eq!(
        planned_groups.groups.get("tuwunel-kvm"),
        Some(&vec![".#nixosTests.x86_64-linux.tuwunel-vmtest".to_owned()])
    );

    // 7. Execute the actual emitted ARC preflight script under bash against mock
    //    generic-baseline and userns-nix-sandbox runner-tier.json manifests.
    #[cfg(unix)]
    {
        let preflight_step = parsed_many["jobs"]["test"]["steps"]
            .as_sequence()
            .unwrap()
            .iter()
            .find(|s| {
                s.get("id").and_then(serde_yaml::Value::as_str) == Some("canix-k8s-preflight")
            })
            .expect("ARC preflight step");
        let raw_script = preflight_step["run"].as_str().expect("run script");

        for (tier_json, expected_tier, expected_sandbox, expected_remote) in [
            (
                r#"{"tier":"generic-baseline","sandbox":false}"#,
                "generic-baseline",
                "false",
                "local",
            ),
            (
                r#"{"tier":"userns-nix-sandbox","sandbox":true}"#,
                "userns-nix-sandbox",
                "true",
                "daemon",
            ),
        ] {
            let sandbox = TempDir::new().expect("preflight sandbox");
            let fake_bin = sandbox.path().join("bin");
            let fake_nix_store = sandbox.path().join("nix-store");
            let fake_nix_db = sandbox.path().join("db.sqlite");
            let fake_manifest = sandbox.path().join("runner-tier.json");
            let fake_daemon_sock = sandbox.path().join("nix-daemon.sock");
            let _fake_daemon_listener = std::os::unix::net::UnixListener::bind(&fake_daemon_sock)
                .expect("bind fake nix-daemon socket");
            let gh_env = sandbox.path().join("github_env");
            let gh_out = sandbox.path().join("github_output");
            let runner_tmp = sandbox.path().join("tmp");
            fs::create_dir_all(&fake_bin).expect("mkdir bin");
            fs::create_dir_all(&fake_nix_store).expect("mkdir store");
            fs::create_dir_all(&runner_tmp).expect("mkdir tmp");
            fs::write(&fake_nix_db, b"sqlite").expect("write db");
            fs::write(&fake_manifest, tier_json).expect("write manifest");
            fs::write(&gh_env, "").expect("write gh_env");
            fs::write(&gh_out, "").expect("write gh_out");
            for tool in ["nix", "attic", "sccache", "skopeo"] {
                use std::os::unix::fs::PermissionsExt;
                let tool_path = fake_bin.join(tool);
                fs::write(&tool_path, "#!/usr/bin/env bash\nexit 0\n").expect("write stub");
                fs::set_permissions(&tool_path, fs::Permissions::from_mode(0o755)).expect("chmod");
            }
            let rewritten = raw_script
                .replace("/nix/store", fake_nix_store.to_str().unwrap())
                .replace("/nix/var/nix/db/db.sqlite", fake_nix_db.to_str().unwrap())
                .replace(
                    "/run/canix/runner-tier.json",
                    fake_manifest.to_str().unwrap(),
                );
            let path_env = format!(
                "{}:{}",
                fake_bin.display(),
                std::env::var("PATH").unwrap_or_default()
            );
            let exec_out = std::process::Command::new("bash")
                .arg("-c")
                .arg(&rewritten)
                .env("PATH", path_env)
                .env("NIX_REMOTE", "local")
                .env("NIX_DAEMON_SOCKET_PATH", &fake_daemon_sock)
                .env("RUNNER_TEMP", &runner_tmp)
                .env("GITHUB_ENV", &gh_env)
                .env("GITHUB_OUTPUT", &gh_out)
                .output()
                .expect("run ARC preflight script");
            assert!(
                exec_out.status.success(),
                "preflight failed for {expected_tier}: stderr={}",
                String::from_utf8_lossy(&exec_out.stderr)
            );
            let env_written = fs::read_to_string(&gh_env).expect("read gh_env");
            let out_written = fs::read_to_string(&gh_out).expect("read gh_out");
            assert!(
                env_written.contains(&format!("CANIX_K8S_RUNNER_TIER={expected_tier}")),
                "env:\n{env_written}"
            );
            assert!(
                env_written.contains(&format!("CANIX_K8S_NIX_SANDBOX={expected_sandbox}")),
                "env:\n{env_written}"
            );
            assert!(
                env_written.contains(&format!("NIX_REMOTE={expected_remote}")),
                "env:\n{env_written}"
            );
            assert!(
                out_written.contains(&format!("sandbox={expected_sandbox}")),
                "out:\n{out_written}"
            );
        }
    }
}

#[test]
fn pr198_review_regressions_kvm_groups_system_outputs_path_deps_single_pass_and_independent_eval() {
    // 1. Honor global `kvm = true` for arbitrarily named groups when no explicit/automatic
    //    installable classification partitions KVM from non-KVM groups.
    {
        let dir = TempDir::new().expect("tempdir");
        fs::write(dir.path().join("flake.nix"), "{ outputs = _: {}; }\n").expect("flake.nix");
        fs::write(
            dir.path().join("simit.toml"),
            r#"[ci]
platform = "github"
provider = "actions"
runtime = "nix"
runner_profile = "canix-k8s-v1"
nix_builds = [
  ".#integration",
  ".#regression",
]

[ci.nix_build]
only = true
kvm = true
capture_results = true

[ci.nix_build.groups]
integration = [".#integration"]
regression = [".#regression"]
"#,
        )
        .expect("write simit.toml");

        let out = common::simit()
            .current_dir(dir.path())
            .args(["init", "ci", "--platform", "github", "--runtime", "nix"])
            .output()
            .expect("init ci");
        assert!(
            out.status.success(),
            "stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let wf = fs::read_to_string(dir.path().join(".github/workflows/nix-builds.yaml"))
            .expect("read nix-builds.yaml");
        let parsed: serde_yaml::Value = serde_yaml::from_str(&wf).expect("parse nix-builds yaml");
        let includes = parsed["jobs"]["build"]["strategy"]["matrix"]["include"]
            .as_sequence()
            .expect("matrix include");
        assert_eq!(includes.len(), 2);
        for row in includes {
            let group = row["group"].as_str().expect("group name");
            let runner = row["runner"].as_str().expect("runner expr");
            let kvm = row["kvm"].as_str().expect("kvm flag");
            assert!(
                runner.contains(CANIX_K8S_KVM_V1.label),
                "group {group} must route to KVM pool when global kvm=true without narrower partition: {runner}"
            );
            assert_eq!(
                kvm, "true",
                "group {group} must preserve matrix.kvm=true for hosted fallback"
            );
        }

        // Explicit `kvm_installables` provides a narrower partition: only `integration` gets KVM.
        fs::write(
            dir.path().join("simit.toml"),
            r#"[ci]
platform = "github"
provider = "actions"
runtime = "nix"
runner_profile = "canix-k8s-v1"
nix_builds = [
  ".#integration",
  ".#regression",
]

[ci.nix_build]
only = true
kvm = true
kvm_installables = [".#integration"]
capture_results = true

[ci.nix_build.groups]
integration = [".#integration"]
regression = [".#regression"]
"#,
        )
        .expect("write narrowed simit.toml");
        let narrowed = common::simit()
            .current_dir(dir.path())
            .args(["init", "ci", "--platform", "github", "--runtime", "nix"])
            .output()
            .expect("init ci narrowed");
        assert!(
            narrowed.status.success(),
            "stderr: {}",
            String::from_utf8_lossy(&narrowed.stderr)
        );
        let wf2 = fs::read_to_string(dir.path().join(".github/workflows/nix-builds.yaml"))
            .expect("read narrowed nix-builds.yaml");
        let parsed2: serde_yaml::Value = serde_yaml::from_str(&wf2).expect("parse narrowed yaml");
        let includes2 = parsed2["jobs"]["build"]["strategy"]["matrix"]["include"]
            .as_sequence()
            .expect("narrowed include");
        for row in includes2 {
            let group = row["group"].as_str().expect("group");
            let runner = row["runner"].as_str().expect("runner");
            let kvm = row["kvm"].as_str().expect("kvm");
            if group == "integration" {
                assert!(runner.contains(CANIX_K8S_KVM_V1.label));
                assert_eq!(kvm, "true");
            } else {
                assert!(runner.contains(CANIX_K8S_CPU_V1.label));
                assert_eq!(kvm, "false");
            }
        }
    }

    // 2. Recognize every supported system-qualified output (`formatter`, `defaultPackage`,
    //    `devShell`, `ociImages`, `dockerImages`) before consolidated grouping & native rendering.
    {
        assert_eq!(
            infer_installable_system(".#formatter.x86_64-linux").as_deref(),
            Some("x86_64-linux")
        );
        assert_eq!(
            infer_installable_system(".#formatter.aarch64-darwin").as_deref(),
            Some("aarch64-darwin")
        );
        assert_eq!(
            infer_installable_system(".#defaultPackage.x86_64-linux").as_deref(),
            Some("x86_64-linux")
        );
        assert_eq!(
            infer_installable_system(".#devShell.aarch64-darwin").as_deref(),
            Some("aarch64-darwin")
        );
        assert_eq!(
            infer_installable_system(".#ociImages.x86_64-linux.app").as_deref(),
            Some("x86_64-linux")
        );
        assert_eq!(
            infer_installable_system(".#dockerImages.aarch64-darwin.app").as_deref(),
            Some("aarch64-darwin")
        );

        let installables = vec![
            ".#formatter.x86_64-linux".to_owned(),
            ".#formatter.aarch64-darwin".to_owned(),
            ".#defaultPackage.x86_64-linux".to_owned(),
            ".#devShell.aarch64-darwin".to_owned(),
            ".#ociImages.x86_64-linux.app".to_owned(),
            ".#dockerImages.aarch64-darwin.app".to_owned(),
        ];
        let mut nb = NixBuildConfig::default();
        nb.system_runners
            .insert("x86_64-linux".to_owned(), "ubuntu-24.04".to_owned());
        nb.system_runners
            .insert("aarch64-darwin".to_owned(), "macos-15".to_owned());
        let planned =
            plan_consolidated_nix_groups(&installables, &nb).expect("plan multi-output systems");
        assert_eq!(planned.groups["nix-cpu-x86_64-linux"].len(), 3);
        assert_eq!(planned.groups["nix-cpu-aarch64-darwin"].len(), 3);

        let dir = TempDir::new().expect("tempdir");
        fs::write(dir.path().join("flake.nix"), "{ outputs = _: {}; }\n").expect("flake.nix");
        fs::write(
            dir.path().join("simit.toml"),
            r#"[ci]
platform = "github"
provider = "actions"
runtime = "nix"
runner_profile = "canix-k8s-v1"
k8s_consolidation = "consolidated"
nix_builds = [
  ".#formatter.x86_64-linux",
  ".#formatter.aarch64-darwin",
  ".#defaultPackage.x86_64-linux",
  ".#devShell.aarch64-darwin",
  ".#ociImages.x86_64-linux.app",
  ".#dockerImages.aarch64-darwin.app",
]

[ci.nix_build]
only = true
capture_results = true

[ci.nix_build.system_runners]
x86_64-linux = "ubuntu-24.04"
aarch64-darwin = "macos-15"
"#,
        )
        .expect("write simit.toml");
        let out = common::simit()
            .current_dir(dir.path())
            .args(["init", "ci", "--platform", "github", "--runtime", "nix"])
            .output()
            .expect("init ci native formatter");
        assert!(
            out.status.success(),
            "mixed system outputs should render cleanly after consolidation: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let wf = fs::read_to_string(dir.path().join(".github/workflows/nix-builds.yaml"))
            .expect("read nix-builds.yaml");
        assert!(wf.contains("group: \"nix-cpu-x86_64-linux\""));
        assert!(wf.contains("group: \"nix-cpu-aarch64-darwin\""));
    }

    // 3. Include non-workspace path dependencies in the feature-unification proof.
    {
        let mut member_a = sample_package("member-a", BTreeMap::new(), false, false, None);
        member_a.dependencies.push(Dependency {
            name: "shared-outside".to_owned(),
            source: None,
            path: Some(Utf8PathBuf::from("/workspace/excluded/shared-outside")),
            kind: None,
            optional: false,
            uses_default_features: true,
            features: vec!["feat-a".to_owned()],
            target: None,
            rename: None,
            req: None,
        });
        let mut member_b = sample_package("member-b", BTreeMap::new(), false, false, None);
        member_b.dependencies.push(Dependency {
            name: "shared-outside".to_owned(),
            source: None,
            path: Some(Utf8PathBuf::from("/workspace/excluded/shared-outside")),
            kind: None,
            optional: false,
            uses_default_features: true,
            features: vec!["feat-b".to_owned()],
            target: None,
            rename: None,
            req: None,
        });
        let opts = CiOptions {
            runner_profile: Some(RunnerProfile::CanixK8sV1),
            k8s_consolidation: K8sConsolidation::Consolidated,
            all_features: false,
            ..CiOptions::default()
        };
        assert!(
            matches!(
                analyze_workspace_aggregate_eligibility(&[member_a.clone(), member_b], &opts),
                WorkspaceAggregateDecision::SequentialPackages { .. }
            ),
            "divergent features on an excluded path dependency must retain sequential -p execution"
        );

        // Identical non-workspace path dependency features remain eligible for --workspace.
        let mut member_b_same = sample_package("member-b", BTreeMap::new(), false, false, None);
        member_b_same.dependencies.push(Dependency {
            name: "shared-outside".to_owned(),
            source: None,
            path: Some(Utf8PathBuf::from("../../excluded/shared-outside")),
            kind: None,
            optional: false,
            uses_default_features: true,
            features: vec!["feat-a".to_owned()],
            target: None,
            rename: None,
            req: None,
        });
        assert_eq!(
            analyze_workspace_aggregate_eligibility(&[member_a, member_b_same], &opts),
            WorkspaceAggregateDecision::WorkspaceAggregate
        );

        // Intra-workspace feature-free path dependency remains eligible for --workspace.
        let mut ws_a = sample_package("ws-a", BTreeMap::new(), false, false, None);
        ws_a.dependencies.push(Dependency {
            name: "ws-b".to_owned(),
            source: None,
            path: Some(Utf8PathBuf::from("../ws-b")),
            kind: None,
            optional: false,
            uses_default_features: true,
            features: Vec::new(),
            target: None,
            rename: None,
            req: None,
        });
        let ws_b = sample_package("ws-b", BTreeMap::new(), false, false, None);
        assert_eq!(
            analyze_workspace_aggregate_eligibility(&[ws_a, ws_b], &opts),
            WorkspaceAggregateDecision::WorkspaceAggregate
        );
    }

    // 4. Preserve non-bailing single-pass behavior across repository checks and all
    //    qualification batches (both single-batch and multi-batch) while keeping the
    //    terminal gate-outcome assertion.
    {
        let k8s = K8sProfileContext::new(
            RunnerProfile::CanixK8sV1,
            K8sConsolidation::Consolidated,
            false,
        );
        let single_batch_pkgs = vec![sample_package("solo", BTreeMap::new(), false, false, None)];
        let sp_opts = CiOptions {
            runner_profile: Some(RunnerProfile::CanixK8sV1),
            k8s_consolidation: K8sConsolidation::Consolidated,
            single_pass: true,
            with_audit: true,
            ..CiOptions::default()
        };
        let (single_wf, _) = render_consolidated_rust_workflow(
            &single_batch_pkgs,
            SelfCheckOptions {
                enabled: false,
                release: false,
                runner_override: None,
                windows_runner_override: None,
                packages: &[],
                workspace: true,
            },
            &default_runners("ubuntu-latest"),
            &sp_opts,
            k8s,
        )
        .expect("single-batch single-pass workflow");
        let parsed: serde_yaml::Value =
            serde_yaml::from_str(&single_wf.content).expect("parse single-batch yaml");
        let steps = parsed["jobs"]["test"]["steps"]
            .as_sequence()
            .expect("test steps");
        for name in [
            "Format check",
            "Check flake",
            "Run consolidated workspace qualification gates",
        ] {
            let step = steps
                .iter()
                .find(|s| s["name"].as_str() == Some(name))
                .unwrap_or_else(|| panic!("missing step {name}"));
            assert_eq!(
                step["continue-on-error"].as_bool(),
                Some(true),
                "step {name} must set continue-on-error: true in single-pass mode"
            );
            assert!(
                step["id"].as_str().is_some(),
                "step {name} must have an explicit step id in single-pass mode"
            );
        }
        let finalizer = steps
            .iter()
            .find(|s| s["name"].as_str() == Some("Finalize single-pass steps"))
            .expect("Finalize single-pass steps");
        assert_eq!(finalizer["if"].as_str(), Some("always()"));
        let assert_step = steps
            .iter()
            .find(|s| s["name"].as_str() == Some("Assert all consolidated gate outcomes"))
            .expect("Assert all consolidated gate outcomes");
        assert_eq!(assert_step["if"].as_str(), Some("${{ !cancelled() }}"));

        // Multi-batch single-pass: batch 1 and subsequent batches all run non-bailing.
        let many_pkgs: Vec<Package> = (0..40)
            .map(|i| {
                sample_package(
                    &format!("sp-member-{i:02}-with-extra-long-crate-identifier"),
                    BTreeMap::from([
                        ("default".to_owned(), vec!["std".to_owned()]),
                        ("std".to_owned(), vec![]),
                    ]),
                    true,
                    true,
                    Some("1.88"),
                )
            })
            .collect();
        let many_opts = CiOptions {
            runner_profile: Some(RunnerProfile::CanixK8sV1),
            k8s_consolidation: K8sConsolidation::Consolidated,
            single_pass: true,
            with_nextest: true,
            with_docs: true,
            with_msrv: true,
            ..CiOptions::default()
        };
        let (many_wf, _) = render_consolidated_rust_workflow(
            &many_pkgs,
            SelfCheckOptions {
                enabled: false,
                release: false,
                runner_override: None,
                windows_runner_override: None,
                packages: &[],
                workspace: true,
            },
            &default_runners("ubuntu-latest"),
            &many_opts,
            k8s,
        )
        .expect("multi-batch single-pass workflow");
        let parsed_many: serde_yaml::Value =
            serde_yaml::from_str(&many_wf.content).expect("parse multi-batch yaml");
        let many_steps = parsed_many["jobs"]["test"]["steps"]
            .as_sequence()
            .expect("many steps");
        let batch_steps: Vec<&serde_yaml::Value> = many_steps
            .iter()
            .filter(|s| {
                s["name"].as_str().is_some_and(|n| {
                    n.starts_with("Run consolidated workspace qualification gates (batch ")
                })
            })
            .collect();
        assert!(
            batch_steps.len() >= 2,
            "expected multi-batch workflow, got {}",
            batch_steps.len()
        );
        for batch in batch_steps {
            assert_eq!(
                batch["continue-on-error"].as_bool(),
                Some(true),
                "batch {:?} must set continue-on-error: true",
                batch["name"]
            );
            assert!(batch["id"].as_str().is_some());
        }
        assert!(many_wf.content.contains("Finalize single-pass steps"));
        assert!(
            many_wf
                .content
                .contains("Assert all consolidated gate outcomes")
        );
    }

    // 5. Retain independent flake evaluation during consolidation even when
    //    `nix_flake_check = false`, and track it in before/after inventories.
    {
        let pkgs = vec![sample_package(
            "eval-pkg",
            BTreeMap::new(),
            false,
            false,
            None,
        )];
        for components in [vec![], vec![CiComponent::FlakeEvaluation]] {
            let opts = CiOptions {
                runner_profile: Some(RunnerProfile::CanixK8sV1),
                k8s_consolidation: K8sConsolidation::Consolidated,
                independent_lanes: true,
                nix_flake_check: false,
                k8s_kvm_primary: true,
                components,
                ..CiOptions::default()
            };
            let unconsolidated = compute_unconsolidated_inventory(
                &pkgs,
                &opts,
                false,
                &[],
                &NixBuildConfig::default(),
            );
            assert!(
                unconsolidated
                    .gates
                    .iter()
                    .any(|g| { g.command_kind == GateCommandKind::FlakeCheck && !g.include_tests }),
                "unconsolidated inventory must retain independent flake evaluation gate"
            );
            assert!(
                !unconsolidated
                    .gates
                    .iter()
                    .any(|g| g.command_kind == GateCommandKind::FlakeCheck && g.include_tests),
                "realization must remain disabled when nix_flake_check = false"
            );
            let (wf, plan) = render_consolidated_rust_workflow(
                &pkgs,
                SelfCheckOptions {
                    enabled: false,
                    release: false,
                    runner_override: None,
                    windows_runner_override: None,
                    packages: &[],
                    workspace: true,
                },
                &default_runners("ubuntu-latest"),
                &opts,
                K8sProfileContext::new(
                    RunnerProfile::CanixK8sV1,
                    K8sConsolidation::Consolidated,
                    false,
                ),
            )
            .expect("independent evaluation consolidated workflow");
            assert!(
                plan.after_inventory
                    .gates
                    .iter()
                    .any(|g| g.command_kind == GateCommandKind::FlakeCheck && !g.include_tests)
            );
            assert!(
                wf.content
                    .contains("nix flake check --no-build --all-systems --no-update-lock-file"),
                "consolidated workflow must retain independent flake evaluation:\n{}",
                wf.content
            );
            assert!(
                !wf.content.contains("Realize complete flake checks"),
                "realization step must not be emitted when nix_flake_check = false"
            );
            assert!(
                !wf.content.contains(CANIX_K8S_KVM_V1.label),
                "evaluation-only independent lanes must not schedule on KVM pool"
            );
        }

        // When nix_flake_check = true with independent_lanes = true, retain BOTH
        // evaluation (--no-build --all-systems) and realization.
        let both_opts = CiOptions {
            runner_profile: Some(RunnerProfile::CanixK8sV1),
            k8s_consolidation: K8sConsolidation::Consolidated,
            independent_lanes: true,
            nix_flake_check: true,
            ..CiOptions::default()
        };
        let (both_wf, both_plan) = render_consolidated_rust_workflow(
            &pkgs,
            SelfCheckOptions {
                enabled: false,
                release: false,
                runner_override: None,
                windows_runner_override: None,
                packages: &[],
                workspace: true,
            },
            &default_runners("ubuntu-latest"),
            &both_opts,
            K8sProfileContext::new(
                RunnerProfile::CanixK8sV1,
                K8sConsolidation::Consolidated,
                false,
            ),
        )
        .expect("independent eval + realize consolidated workflow");
        assert!(
            both_wf
                .content
                .contains("nix flake check --no-build --all-systems --no-update-lock-file")
        );
        assert!(
            both_wf
                .content
                .contains("nix flake check --no-update-lock-file")
        );
        assert!(
            both_plan
                .after_inventory
                .gates
                .iter()
                .any(|g| g.command_kind == GateCommandKind::FlakeCheck && !g.include_tests)
        );
        assert!(
            both_plan
                .after_inventory
                .gates
                .iter()
                .any(|g| g.command_kind == GateCommandKind::FlakeCheck && g.include_tests)
        );
    }
}

#[test]
fn pr198_review_regressions_docker_nix_builds_stay_hosted_and_consolidated_independent_lanes_checkout_head()
 {
    // 1. Matrix Nix build with Docker-dependent `extra_setup` stays on hosted runners and uses
    //    hosted Nix/setup steps even under `runner_profile = "canix-k8s-v1"`.
    {
        let dir = TempDir::new().expect("matrix docker tempdir");
        fs::write(dir.path().join("flake.nix"), "{ outputs = _: {}; }\n").expect("flake.nix");
        fs::write(
            dir.path().join("simit.toml"),
            r#"[ci]
platform = "github"
provider = "actions"
runtime = "nix"
runner_profile = "canix-k8s-v1"
nix_builds = [".#checks.x86_64-linux.app"]

[ci.nix_build]
only = true
extra_setup = ["docker info"]
"#,
        )
        .expect("write matrix docker simit.toml");

        let out = common::simit()
            .current_dir(dir.path())
            .args(["init", "ci", "--platform", "github", "--runtime", "nix"])
            .output()
            .expect("init ci matrix docker");
        assert!(
            out.status.success(),
            "stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let wf = fs::read_to_string(dir.path().join(".github/workflows/nix-builds.yaml"))
            .expect("read matrix nix-builds.yaml");
        let parsed: serde_yaml::Value = serde_yaml::from_str(&wf).expect("parse yaml");
        assert_eq!(
            parsed["jobs"]["build"]["runs-on"].as_str(),
            Some("ubuntu-latest"),
            "Docker-dependent matrix Nix build must stay on hosted runner:\n{wf}"
        );
        assert!(
            !wf.contains(CANIX_K8S_CPU_V1.label),
            "Docker-dependent matrix Nix build must not reference ARC CPU pool:\n{wf}"
        );
        assert!(
            !wf.contains("ARC image preflight"),
            "Docker-dependent matrix Nix build must use hosted Nix setup:\n{wf}"
        );
        assert!(
            wf.contains("docker info"),
            "setup command must be preserved"
        );
    }

    // 2. Grouped Nix build and dependency job with Docker-dependent `extra_setup` both stay on
    //    hosted runners under `runner_profile = "canix-k8s-v1"`.
    {
        let dir = TempDir::new().expect("grouped docker tempdir");
        fs::write(dir.path().join("flake.nix"), "{ outputs = _: {}; }\n").expect("flake.nix");
        fs::write(
            dir.path().join("simit.toml"),
            r#"[ci]
platform = "github"
provider = "actions"
runtime = "nix"
runner_profile = "canix-k8s-v1"
nix_builds = [".#checks.x86_64-linux.app"]

[ci.nix_build]
only = true
capture_results = true
check_systems = ["x86_64-linux"]
extra_setup = ["docker info"]
dependency_installables = [".#packages.x86_64-linux.deps"]

[ci.nix_build.groups]
app = [".#checks.x86_64-linux.app"]
"#,
        )
        .expect("write grouped docker simit.toml");

        let out = common::simit()
            .current_dir(dir.path())
            .args(["init", "ci", "--platform", "github", "--runtime", "nix"])
            .output()
            .expect("init ci grouped docker");
        assert!(
            out.status.success(),
            "stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let wf = fs::read_to_string(dir.path().join(".github/workflows/nix-builds.yaml"))
            .expect("read grouped nix-builds.yaml");
        let parsed: serde_yaml::Value = serde_yaml::from_str(&wf).expect("parse yaml");
        assert_eq!(
            parsed["jobs"]["build"]["runs-on"].as_str(),
            Some("ubuntu-latest"),
            "Docker-dependent grouped Nix build must stay on hosted runner:\n{wf}"
        );
        assert_eq!(
            parsed["jobs"]["dependencies"]["runs-on"].as_str(),
            Some("ubuntu-latest"),
            "Docker-dependent Nix dependency job must stay on hosted runner:\n{wf}"
        );
        assert!(
            !wf.contains(CANIX_K8S_CPU_V1.label),
            "Docker-dependent grouped/dependency Nix jobs must not reference ARC CPU pool:\n{wf}"
        );
        assert!(
            !wf.contains("ARC image preflight"),
            "Docker-dependent grouped/dependency Nix jobs must use hosted Nix setup:\n{wf}"
        );
    }

    // 3. Consolidating `independent_lanes = true` preserves source-head checkout (`repository` +
    //    `ref` + `persist-credentials: false`) matching independent lanes and required gates.
    {
        let pkgs = vec![sample_package("alpha", BTreeMap::new(), false, false, None)];
        let opts = CiOptions {
            runner_profile: Some(RunnerProfile::CanixK8sV1),
            k8s_consolidation: K8sConsolidation::Consolidated,
            independent_lanes: true,
            ..CiOptions::default()
        };
        let (wf, _) = render_consolidated_rust_workflow(
            &pkgs,
            SelfCheckOptions {
                enabled: false,
                release: false,
                runner_override: None,
                windows_runner_override: None,
                packages: &[],
                workspace: true,
            },
            &default_runners("ubuntu-latest"),
            &opts,
            K8sProfileContext::new(
                RunnerProfile::CanixK8sV1,
                K8sConsolidation::Consolidated,
                false,
            ),
        )
        .expect("render consolidated independent lanes");
        assert!(
            wf.content
                .contains("repository: ${{ github.event.pull_request.head.repo.full_name || github.repository }}"),
            "consolidated independent_lanes workflow must check out PR head repo:\n{}",
            wf.content
        );
        assert!(
            wf.content
                .contains("ref: ${{ github.event.pull_request.head.sha || github.sha }}"),
            "consolidated independent_lanes workflow must check out PR head sha:\n{}",
            wf.content
        );
        assert!(wf.content.contains("persist-credentials: false"));
    }
}

#[test]
fn native_tests_and_marketplace_publishers_cannot_select_catalog_runners() {
    for section in [
        "[[ci.native_tests]]\nid = 'native'",
        "[vscode]\nextension_dir = 'extension'",
        "[jetbrains]\nplugin_xml_id = 'com.example.plugin'",
    ] {
        for profile in [
            "",
            "runner_profile = 'canix-k8s-v1'\nallow_public_k8s_pool = true",
        ] {
            let config =
                format!("[ci]\nplatform = 'github'\nruntime = 'nix'\n{profile}\n{section}\n");
            load_project_config_toml(&format!("{config}runner = 'ubuntu-latest'\n")).unwrap();
            for label in [
                CANIX_K8S_CPU_V1.label,
                CANIX_K8S_KVM_V1.label,
                CANIX_K8S_PUBLIC_V1.label,
                "CANIX-K8S-PUBLIC-V1",
            ] {
                let err =
                    load_project_config_toml(&format!("{config}runner = '{label}'\n")).unwrap_err();
                assert!(
                    err.to_string().contains("profile catalog"),
                    "{section}: {err:#}"
                );
            }
        }
    }
}

#[test]
fn implicit_groups_reject_reserved_inputs_and_retained_expressions() {
    for name in ["SIMIT_CI_ENGINE", "SIMIT_NIX_PLAN", "INSTALLABLES"] {
        let config = format!(
            "[ci]\nrunner_profile = 'canix-k8s-v1'\nk8s_consolidation = 'consolidated'\nnix_builds = ['.#app']\n[ci.nix_build.extra_env]\n{name} = './other'\n"
        );
        let err = load_project_config_toml(&config).unwrap_err();
        assert!(
            err.to_string().contains("reserved runtime variable"),
            "{err:#}"
        );
        let build = NixBuildConfig {
            extra_env: BTreeMap::from([(name.into(), "./other".into())]),
            ..Default::default()
        };
        assert!(plan_consolidated_nix_groups(&[".#app".into()], &build).is_err());
    }
    let build = NixBuildConfig {
        post_build: vec!["echo ${{ github.ref }}".into()],
        ..Default::default()
    };
    assert!(plan_consolidated_nix_groups(&[".#app".into()], &build).is_err());
}

#[test]
fn local_consolidated_replays_isolate_gate_files_and_clean_up() {
    let root = TempDir::new().unwrap();
    let shared = root.path().join("shared tmp");
    fs::create_dir(&shared).unwrap();
    // Run the second repository between the first one's initialization and
    // inventory read. Neither run inherits the other's temporary directory.
    for (name, nested) in [
        (
            "first",
            "env -u RUNNER_TEMP bash ../second/scripts/ci-local.sh",
        ),
        ("second", ""),
    ] {
        let (workflow, _) = render_consolidated_rust_workflow(
            &[sample_package(name, BTreeMap::new(), false, false, None)],
            disabled_self_check(),
            &default_runners("ubuntu-24.04"),
            &CiOptions {
                partial_workspace_selection: true,
                ..CiOptions::default()
            },
            K8sProfileContext::new(
                RunnerProfile::CanixK8sV1,
                K8sConsolidation::Consolidated,
                false,
            ),
        )
        .unwrap();
        let ci = simit::config::CiConfig {
            single_pass: name == "second",
            local_gate_steps: vec![simit::config::LocalGateStep {
                name: "Check inventory".into(),
                run: format!(
                    r#"dir="${{RUNNER_TEMP:-$TMPDIR}}"
printf '%s\n' {name} >> "$dir/simit-gate-outcomes.tsv"
{nested}
grep -Fx 'pkg:{name}:test' "$dir/simit-expected-gates.txt"
grep -Fx '{name}' "$dir/simit-gate-outcomes.tsv""#
                ),
            }],
            ..Default::default()
        };
        let script = ci::local::local_gate_script(&[workflow], &ci).unwrap();
        let path = root.path().join(name).join(script.relative_path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, script.content).unwrap();
    }

    let mut replay = std::process::Command::new("bash");
    replay
        .arg(root.path().join("first/scripts/ci-local.sh"))
        .env_remove("RUNNER_TEMP")
        .env("TMPDIR", &shared)
        .env(
            "SIMIT_LOCAL_ONLY",
            "^Initialize consolidated|^Check inventory$",
        );
    let result = replay.output().unwrap();
    assert!(result.status.success(), "{result:?}");
    assert!(fs::read_dir(&shared).unwrap().next().is_none());

    // A partial replay must not accept results from a previous invocation.
    let failure = replay
        .env("RUNNER_TEMP", &shared)
        .env("SIMIT_LOCAL_ONLY", "^Assert all consolidated")
        .output()
        .unwrap();
    assert!(!failure.status.success());
    assert!(String::from_utf8_lossy(&failure.stderr).contains("missing expected gate list"));
    assert!(fs::read_dir(&shared).unwrap().next().is_none());
}

#[test]
fn consolidation_checks_msrv_for_every_selected_member() {
    let packages = [
        sample_package("valid", BTreeMap::new(), false, false, Some("1.88")),
        sample_package("missing", BTreeMap::new(), false, false, None),
    ];
    let mut options = CiOptions {
        with_msrv: true,
        ..Default::default()
    };
    let error = plan_consolidated_rust_ci(&packages, &options, false).unwrap_err();
    assert!(
        error.to_string().contains("package.rust-version"),
        "{error:#}"
    );
    options.exclude_packages.push("missing".into());
    let plan = plan_consolidated_rust_ci(&packages, &options, false).unwrap();
    assert!(plan.recorded_steps.iter().any(|step| {
        step.gate_id == "pkg:valid:msrv"
            && step.command.contains("nix develop .#msrv -c cargo check")
    }));
}

fn assert_profile_checkouts(workflow: &serde_yaml::Value) {
    for (id, job) in workflow["jobs"].as_mapping().unwrap() {
        if id == "changes" {
            continue;
        }
        let checkout = job["steps"]
            .as_sequence()
            .unwrap()
            .iter()
            .find(|step| step["name"] == "Checkout")
            .unwrap();
        assert_eq!(
            checkout["with"]["repository"],
            "${{ github.event.pull_request.head.repo.full_name || github.repository }}",
            "{id:?}"
        );
        assert_eq!(
            checkout["with"]["ref"], "${{ github.event.pull_request.head.sha || github.sha }}",
            "{id:?}"
        );
        assert_eq!(checkout["with"]["persist-credentials"], false);
    }
}

fn assert_trusted_cache_saves(job: &serde_yaml::Value, expected: usize) {
    let mut saves = 0;
    let mut restores = 0;
    for step in job["steps"].as_sequence().unwrap() {
        let Some(action) = step["uses"].as_str() else {
            continue;
        };
        assert!(!action.starts_with("actions/cache@"), "{action}");
        if action.starts_with("actions/cache/save@") {
            let condition = step["if"].as_str().unwrap();
            assert!(
                condition.contains(k8s_profile::TRUSTED_EVENT_PREDICATE),
                "{condition}"
            );
            saves += 1;
        } else if action.starts_with("actions/cache/restore@") {
            assert!(step.get("if").is_none());
            restores += 1;
        }
    }
    assert_eq!((restores, saves), (expected, expected));
}

#[test]
fn profile_jobs_share_source_head_bound_arc_fanout_and_save_only_on_trusted_events() {
    for (mode, independent) in [
        ("placement-only", true),
        ("placement-only", false),
        ("consolidated", false),
    ] {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        fs::write(root.join("flake.nix"), "{ outputs = _: {}; }\n").unwrap();
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = 'demo'\nversion = '0.1.0'\nedition = '2024'\n",
        )
        .unwrap();
        fs::create_dir(root.join("src")).unwrap();
        fs::write(root.join("src/lib.rs"), "").unwrap();
        let mut config = format!(
            r#"[ci]
platform = "github"
provider = "actions"
runtime = "nix"
runner_profile = "canix-k8s-v1"
k8s_consolidation = "{mode}"
allow_public_k8s_pool = true
independent_lanes = {independent}
with_nix_cargo_cache = true
nix_builds = [".#app", ".#special"]
[[ci.native_tests]]
id = "windows"
runner = "windows-2025"
[[ci.target_smokes]]
id = "cross"
runner = "macos-15"
nix_build = ".#cross"
run = "./smoke"
[[ci.required_gates]]
id = "first"
run = "nix build .#app"
[[ci.required_gates]]
id = "second"
run = "nix eval .#nixosTests.x86_64-linux.protected-pool"
[[ci.required_gates]]
id = "vm"
run = "nix build .#nixosTests.x86_64-linux.protected-pool"
[[ci.required_gates]]
id = "custom"
run = "nix build --no-link '.#special'"
[ci.nix_build]
kvm_installables = [".#special"]
"#
        );
        if mode == "consolidated" {
            config.push_str("capture_results = true\ncache_installables = ['.#deps']\n[ci.nix_build.groups]\napps = ['.#app', '.#special']\n");
        }
        fs::write(root.join("simit.toml"), config).unwrap();
        let out = common::simit()
            .current_dir(root)
            .args(["init", "ci", "--platform", "github", "--runtime", "nix"])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let workflow = |name: &str| {
            let text =
                fs::read_to_string(root.join(format!(".github/workflows/{name}.yaml"))).unwrap();
            let parsed = serde_yaml::from_str(&text).unwrap();
            assert_profile_checkouts(&parsed);
            parsed
        };
        let ci = workflow("ci");
        let jobs = &ci["jobs"];
        let matrix = workflow("nix-builds");
        let smoke = workflow("target-smokes");
        assert_eq!(
            workflow("native-tests")["jobs"]["native-test-windows"]["runs-on"],
            "windows-2025"
        );
        assert_trusted_cache_saves(&jobs[if independent { "rust" } else { "test" }], 1);
        for id in ["gate-vm", "gate-custom"] {
            let job = &jobs[id];
            assert_eq!(
                job["runs-on"],
                k8s_profile::kvm_runs_on_expr("ubuntu-latest")
            );
            for name in ["Verify ARC KVM capability", "Enable hosted KVM"] {
                assert!(
                    job["steps"]
                        .as_sequence()
                        .unwrap()
                        .iter()
                        .any(|step| step["name"] == name)
                );
            }
        }
        for id in ["gate-first", "gate-second"] {
            assert!(
                jobs[id]["runs-on"]
                    .as_str()
                    .unwrap()
                    .contains(CANIX_K8S_CPU_V1.label)
            );
        }
        if mode == "consolidated" {
            let mut previous = "test";
            for id in ["gate-first", "gate-second", "gate-vm", "gate-custom"] {
                assert_eq!(
                    jobs[id]["needs"],
                    serde_yaml::to_value(["changes", previous]).unwrap()
                );
                assert_eq!(jobs[id]["if"], jobs["test"]["if"]);
                previous = id;
            }
            assert_eq!(matrix["jobs"]["build"]["strategy"]["max-parallel"], 1);
            assert_eq!(
                smoke["jobs"]["build-target-smoke-cross"]["runs-on"],
                "ubuntu-latest"
            );
            assert_trusted_cache_saves(&matrix["jobs"]["build"], 2);
        } else {
            assert_eq!(
                jobs["gate-first"]["needs"],
                serde_yaml::to_value(["changes"]).unwrap()
            );
        }
    }
}
