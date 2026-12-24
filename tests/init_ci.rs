use std::fs;
use std::path::Path;
use std::process::Command;

use tempfile::TempDir;

mod common;
#[path = "init_ci/crow.rs"]
mod crow;

fn simit() -> Command {
    common::simit()
}

fn init_package(with_flake: bool) -> TempDir {
    let temp = TempDir::new().unwrap();
    let root = temp.path();

    fs::write(
        root.join("Cargo.toml"),
        r#"[package]
name = "demo"
version = "0.1.0"
edition = "2024"
rust-version = "1.85"
license = "MIT"
"#,
    )
    .unwrap();
    fs::create_dir(root.join("src")).unwrap();
    fs::write(root.join("src/main.rs"), "fn main() {}\n").unwrap();

    if with_flake {
        fs::write(root.join("flake.nix"), "{}\n").unwrap();
    }

    temp
}

#[cfg(unix)]
#[test]
fn tracked_rust_format_excludes_modules_in_actions_and_crow() {
    for (provider, platform, path) in [
        ("actions", "github", ".github/workflows/ci.yaml"),
        ("crow", "forgejo", ".crow/build.yaml"),
    ] {
        let temp = init_package(false);
        let root = temp.path();
        let git = |args: &[&str]| {
            let output = Command::new("git")
                .current_dir(root)
                .args(args)
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
        };
        git(&["init", "-q"]);
        let lib = root.join("src/lib.rs");
        // Two-space indentation requires rustfmt to discover the root config.
        let formatted = "mod excluded;\n\npub fn answer() -> u32 {\n  42\n}\n";
        fs::write(&lib, formatted).unwrap();
        fs::write(root.join("src/excluded.rs"), "fn  excluded( ) { }\n").unwrap();
        fs::write(root.join("src/odd '$\nname.rs"), "fn odd() {}\n").unwrap();
        fs::write(root.join("src/crlf.rs"), b"pub fn crlf() {}\r\n").unwrap();
        fs::write(root.join("src/bom.rs"), b"\xef\xbb\xbfpub fn bom() {}\n").unwrap();
        fs::write(root.join("rustfmt.toml"), "tab_spaces = 2\n").unwrap();
        git(&["add", "--", "src"]);
        fs::write(
            root.join("simit.toml"),
            format!(
                "[ci]\nprovider = '{provider}'\nplatform = '{platform}'\nruntime = 'cargo'\nformat_all_rust_files = true\nformat_excludes = ['src/excluded.rs']\n"
            ),
        )
        .unwrap();
        let output = simit()
            .current_dir(root)
            .args(["init", "ci"])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let yaml: serde_yaml::Value =
            serde_yaml::from_str(&fs::read_to_string(root.join(path)).unwrap()).unwrap();
        let command = if provider == "crow" {
            let command = yaml["steps"]
                .as_sequence()
                .unwrap()
                .iter()
                .flat_map(|step| step["commands"].as_sequence().into_iter().flatten())
                .filter_map(serde_yaml::Value::as_str)
                .find(|command| command.contains("git ls-files"))
                .unwrap();
            let unescaped = command.replace("$$", "$");
            assert_eq!(command, unescaped.replace('$', "$$"));
            unescaped
        } else {
            yaml["jobs"]
                .as_mapping()
                .unwrap()
                .values()
                .flat_map(|job| job["steps"].as_sequence().into_iter().flatten())
                .find(|step| step["name"] == "Format check")
                .unwrap()["run"]
                .as_str()
                .unwrap()
                .to_owned()
        };
        let run = || {
            Command::new("sh")
                .current_dir(root)
                .args(["-ec", &command])
                .output()
                .unwrap()
        };
        let output = run();
        assert!(output.status.success(), "{provider}: {output:?}");
        fs::write(&lib, "mod excluded;\npub fn answer()->u32{42}\n").unwrap();
        let output = run();
        assert!(
            !output.status.success() && !output.stdout.is_empty(),
            "{output:?}"
        );
        fs::write(&lib, "mod excluded;\nfn invalid( {\n").unwrap();
        let output = run();
        assert!(
            !output.status.success() && !output.stderr.is_empty(),
            "{output:?}"
        );
    }
}

#[test]
fn native_no_default_checks_require_a_distinct_feature_set() {
    for (provider, platform, path) in [
        ("crow", "forgejo", ".crow/build.yaml"),
        ("actions", "github", ".github/workflows/ci.yaml"),
    ] {
        for (features, all_features, expect_no_default) in [
            ("", true, false),
            ("[features]\nopt = []", false, false),
            ("[features]\ndefault = []\nopt = []", false, false),
            ("[features]\ndefault = []", true, false),
            ("[features]\nopt = []", true, true),
            ("[features]\ndefault = ['opt']\nopt = []", false, true),
        ] {
            let temp = init_package(false);
            let root = temp.path();
            let manifest = root.join("Cargo.toml");
            let text = fs::read_to_string(&manifest).unwrap();
            fs::write(
                manifest,
                format!("{}\n{features}\n", text.replace("1.85", "1.93")),
            )
            .unwrap();
            fs::write(
            root.join("simit.toml"),
            format!(
                "[ci]\nprovider = '{provider}'\nplatform = '{platform}'\nruntime = 'cargo'\nall_features = {all_features}\n"
            ),
        )
        .unwrap();
            let output = simit()
                .current_dir(root)
                .args(["init", "ci"])
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            let workflow = fs::read_to_string(root.join(path)).unwrap();
            assert_eq!(
                workflow.contains("--no-default-features"),
                expect_no_default,
                "{workflow}"
            );
            if provider == "crow" {
                assert!(workflow.contains("rust:1.93-trixie"));
                assert!(workflow.contains("cargo test --locked"));
            }
        }
    }
}

#[test]
fn primary_plan_is_versioned_read_only_and_preserves_other_owners() {
    let temp = init_package(false);
    fs::write(
        temp.path().join("simit.toml"),
        "[ci]\nplatform = 'github'\nprovider = 'actions'\nruntime = 'cargo'\n",
    )
    .unwrap();
    fs::create_dir_all(temp.path().join(".github/workflows")).unwrap();
    let publisher = temp.path().join(".github/workflows/publish-crate.yaml");
    fs::write(&publisher, "project-owned publisher\n").unwrap();
    let before = fs::read(temp.path().join("simit.toml")).unwrap();
    let output = simit()
        .current_dir(temp.path())
        .args(["init", "ci", "--primary-only", "--plan-json"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let plan: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(plan["schema"], "simit.ci-update-plan.v1");
    assert!(
        plan["files"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["relative_path"] == ".github/workflows/ci.yaml")
    );
    assert!(!temp.path().join(".github/workflows/ci.yaml").exists());
    assert_eq!(fs::read(temp.path().join("simit.toml")).unwrap(), before);
    assert_eq!(
        fs::read_to_string(publisher).unwrap(),
        "project-owned publisher\n"
    );
}

#[test]
fn full_plan_patches_changed_project_policy_without_resolving_trust() {
    let temp = init_package(false);
    let root = temp.path();
    // An unexportable signing key makes any trust-root resolution fail.
    fs::write(
        root.join("simit.toml"),
        "[ci]\nplatform = 'github'\nprovider = 'actions'\nruntime = 'cargo'\nwith_deny = true\nwith_artifacts = true\n[release.signing]\nkey = '0000000000000000000000000000000000000000'\n",
    )
    .unwrap();
    let run = |args: &[&str]| {
        simit()
            .current_dir(root)
            .env_remove("SIMIT_MAINTAINERS_GPG")
            .env("GNUPGHOME", root.join("no-keys"))
            .args(args)
            .output()
            .unwrap()
    };
    assert!(!run(&["init", "ci"]).status.success());
    // Publishing workflows fetch the committed trust root, so a plan needs one.
    let missing = run(&["init", "ci", "--plan-json"]);
    assert!(!missing.status.success());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("committed release trust root"));
    fs::create_dir(root.join("keys")).unwrap();
    fs::copy(
        common::maintainer_key_path(),
        root.join("keys/maintainers.gpg"),
    )
    .unwrap();
    // An untracked trust root is not what the publishing workflows fetch.
    let git = |args: &[&str]| {
        let output = Command::new("git")
            .current_dir(root)
            .env("GIT_AUTHOR_NAME", "fixture")
            .env("GIT_AUTHOR_EMAIL", "fixture@example.invalid")
            .env("GIT_COMMITTER_NAME", "fixture")
            .env("GIT_COMMITTER_EMAIL", "fixture@example.invalid")
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{args:?}: {output:?}");
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    };
    git(&["init", "--quiet"]);
    let untracked = run(&["init", "ci", "--plan-json"]);
    assert!(!untracked.status.success());
    assert!(String::from_utf8_lossy(&untracked.stderr).contains("committed release trust root"));
    git(&["add", "keys/maintainers.gpg"]);
    let tree = git(&["write-tree"]);
    let commit = git(&["commit-tree", "-m", "trust root", &tree]);
    git(&["update-ref", "HEAD", &commit]);
    let before = fs::read(root.join("simit.toml")).unwrap();
    let plan = || {
        let output = run(&["init", "ci", "--plan-json"]);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap()
    };
    let paths = |plan: &serde_json::Value, key: &str| {
        plan[key]
            .as_array()
            .into_iter()
            .flatten()
            .map(|file| file["relative_path"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    let first = plan();
    assert_eq!(first["schema"], "simit.ci-update-plan.v2");
    let files = paths(&first, "files");
    assert!(files.contains(&".github/workflows/publish-crate.yaml".to_owned()));
    assert!(!files.iter().any(|path| path.starts_with("keys/")));
    assert_eq!(paths(&first, "patches"), ["deny.toml", "simit.toml"]);
    assert_eq!(fs::read(root.join("simit.toml")).unwrap(), before);
    assert!(!root.join("deny.toml").exists() && !root.join(".github").exists());

    for file in first["files"]
        .as_array()
        .unwrap()
        .iter()
        .chain(first["patches"].as_array().unwrap())
    {
        let path = root.join(file["relative_path"].as_str().unwrap());
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, file["content"].as_str().unwrap()).unwrap();
    }
    let second = plan();
    assert_eq!(second["schema"], "simit.ci-update-plan.v1");
    assert!(second.get("patches").is_none());
    assert_eq!(second["files"], first["files"]);
}

#[test]
fn provider_migration_plan_resets_persisted_step_runners() {
    let temp = init_package(false);
    let root = temp.path();
    fs::write(
        root.join("simit.toml"),
        "[ci]\nplatform = 'forgejo'\nprovider = 'actions'\nruntime = 'cargo'\nrunner = 'codeberg-small'\nstep_runners = { cargo-fmt = 'codeberg-tiny' }\n",
    )
    .unwrap();
    let persisted = |reset: bool| {
        let mut args = vec![
            "init",
            "ci",
            "--plan-json",
            "--ci-provider=actions",
            "--platform=github",
            "--runner=ubuntu-24.04",
        ];
        if reset {
            args.push("--reset-step-runners");
        }
        let output = simit().current_dir(root).args(args).output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let plan: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        plan["patches"]
            .as_array()
            .unwrap()
            .iter()
            .find(|patch| patch["relative_path"] == "simit.toml")
            .unwrap()["content"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    assert!(persisted(false).contains("codeberg-tiny"));
    let reset = persisted(true);
    assert!(!reset.contains("step_runners") && reset.contains("platform = \"github\""));
}

#[test]
fn full_plan_can_render_flake_config_without_persisting_it() {
    let temp = init_package(false);
    let root = temp.path();
    fs::write(
        root.join("flake.nix"),
        "{ outputs = _: { simitConfig = {}; }; }\n",
    )
    .unwrap();
    // A fake evaluator keeps the test independent of a Nix installation.
    let bin = root.join("bin");
    fs::create_dir(&bin).unwrap();
    fs::write(
        bin.join("nix"),
        "#!/bin/sh\nprintf '%s\\n' '{\"ci\":{\"platform\":\"github\",\"provider\":\"actions\",\"runtime\":\"cargo\"}}'\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(bin.join("nix"), fs::Permissions::from_mode(0o755)).unwrap();
    }
    let path = std::env::join_paths(
        std::iter::once(bin).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let plan = |args: &[&str]| {
        simit()
            .current_dir(root)
            .env("PATH", &path)
            .args(args)
            .output()
            .unwrap()
    };
    let primary = plan(&["init", "ci", "--primary-only", "--plan-json"]);
    assert!(
        primary.status.success(),
        "{}",
        String::from_utf8_lossy(&primary.stderr)
    );
    let full = plan(&["init", "ci", "--plan-json"]);
    assert!(
        full.status.success(),
        "{}",
        String::from_utf8_lossy(&full.stderr)
    );
    let full: serde_json::Value = serde_json::from_slice(&full.stdout).unwrap();
    let primary: serde_json::Value = serde_json::from_slice(&primary.stdout).unwrap();
    assert_eq!(full["schema"], "simit.ci-update-plan.v1");
    assert_eq!(full["files"][0], primary["files"][0]);
    // The forgejo migration reads the user runner config; keep it hermetic.
    let migration = simit_with_user_config(root)
        .current_dir(root)
        .env("PATH", &path)
        .args(["init", "ci", "--platform", "forgejo", "--plan-json"])
        .output()
        .unwrap();
    assert!(!migration.status.success());
    let stderr = String::from_utf8_lossy(&migration.stderr);
    assert!(stderr.contains("flake outputs.simitConfig"), "{stderr}");
    assert!(!root.join("simit.toml").exists());
}

#[test]
fn nix_format_jobs_are_uncached_across_providers_and_job_layouts() {
    for (platform, provider, path, step_runners) in [
        ("github", "actions", ".github/workflows/ci.yaml", ""),
        (
            "forgejo",
            "actions",
            ".forgejo/workflows/ci.yaml",
            "step_runners = { cargo-fmt = \"atlas-nix-trusted\" }",
        ),
        ("forgejo", "crow", ".crow/build.yaml", ""),
    ] {
        let temp = init_package(true);
        fs::write(
            temp.path().join("simit.toml"),
            format!("[ci]\nplatform = \"{platform}\"\nprovider = \"{provider}\"\nruntime = \"nix\"\n{step_runners}\n"),
        )
        .unwrap();
        let output = simit_with_user_config(temp.path())
            .current_dir(temp.path())
            .args(["init", "ci"])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let workflow = read(&temp.path().join(path));
        assert_yaml_parses(&workflow);
        let invocation = if provider == "crow" {
            "exec \"$$formatter_exe\" --ci"
        } else {
            "exec \"$formatter_exe\" --ci"
        };
        assert!(
            workflow.contains("formatter_program") && workflow.contains(invocation),
            "{platform}/{provider}: {workflow}"
        );
        assert!(!workflow.contains("treefmt --fail-on-change"));
    }
}

#[test]
fn private_github_runner_generation_preserves_the_compatible_checkout_baseline() {
    let temp = init_package(true);
    fs::write(
        temp.path().join("simit.toml"),
        "[ci]\nplatform = 'github'\nprovider = 'actions'\nruntime = 'nix'\nrunner = 'private-legacy-linux'\nnix_builds = ['.#default']\n[ci.nix_build]\ncapture_results = true\n",
    )
    .unwrap();
    let result = simit()
        .current_dir(temp.path())
        .args([
            "init",
            "ci",
            "--publish-crates",
            "--publish-strategy",
            "members",
        ])
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
    for path in [
        ".github/workflows/ci.yaml",
        ".github/workflows/publish-crate.yaml",
        ".github/workflows/trusted-publish-crate.yaml",
        ".github/workflows/nix-builds.yaml",
    ] {
        let workflow = read(&temp.path().join(path));
        assert_yaml_parses(&workflow);
        assert!(
            workflow.contains(if path.contains("publish-crate") {
                // Candidate builds must not inherit credentials mounted on a
                // private CI/release runner, including with the Nix runtime.
                "runs-on: ubuntu-24.04"
            } else {
                "runs-on: private-legacy-linux"
            }),
            "{path}: {workflow}"
        );
        // Private labels do not attest the Node24 runner minimum. Strict
        // publication jobs use their own known hosted capacity.
        assert!(
            workflow.contains(&simit::render::ci::github_action_ref(
                "actions/checkout",
                if path.contains("publish-crate") {
                    "v7.0.1"
                } else {
                    "v4.3.1"
                }
            )),
            "{path}: {workflow}"
        );
        assert!(
            path.contains("publish-crate")
                || !workflow.contains("actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1"),
            "{path}: {workflow}"
        );
        if path.ends_with("nix-builds.yaml") {
            assert!(workflow.contains("Upload Nix build evidence"));
            assert!(
                workflow.contains(&simit::render::ci::github_action_ref(
                    "actions/upload-artifact",
                    "v4.6.2"
                )),
                "{path}: {workflow}"
            );
            assert!(
                !workflow.contains(&simit::render::ci::github_action_ref(
                    "actions/upload-artifact",
                    "v7.0.1"
                )),
                "{path}: {workflow}"
            );
        }
    }
    assert!(
        simit()
            .current_dir(temp.path())
            .args(["init", "ci", "--publish-crates", "--check", "--diff"])
            .status()
            .unwrap()
            .success()
    );
}

#[test]
fn provider_migration_resets_nix_system_runners_and_accepts_runner() {
    let temp = init_flake_only();
    fs::write(
        temp.path().join("simit.toml"),
        "[ci]\nplatform = \"github\"\nprovider = \"actions\"\nruntime = \"nix\"\nnix_builds = [\".#default\"]\n[ci.nix_system_runners]\nx86_64-linux = \"private-x86\"\n",
    )
    .unwrap();
    let plan = |extra: &[&str]| {
        simit()
            .current_dir(temp.path())
            .args(["init", "ci", "--plan-json", "--runner=ubuntu-24.04"])
            .args(extra)
            .output()
            .unwrap()
    };
    assert!(!plan(&[]).status.success());
    let output = plan(&["--reset-step-runners"]);
    assert!(output.status.success(), "{output:?}");
    let plan: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let config = plan["patches"]
        .as_array()
        .unwrap()
        .iter()
        .find(|patch| patch["relative_path"] == "simit.toml")
        .unwrap()["content"]
        .as_str()
        .unwrap();
    assert!(!config.contains("nix_system_runners") && config.contains("ubuntu-24.04"));
}

#[test]
fn language_ci_migration_resets_nix_system_runners() {
    let temp = init_package(true);
    fs::write(
        temp.path().join("simit.toml"),
        "[ci]\nplatform = \"github\"\nruntime = \"nix\"\nnix_builds = [\".#default\"]\n[ci.nix_system_runners]\nx86_64-linux = \"private-x86\"\n",
    )
    .unwrap();
    let output = simit()
        .current_dir(temp.path())
        .args([
            "init",
            "ci",
            "--runner=ubuntu-24.04",
            "--reset-step-runners",
        ])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let persisted = read(&temp.path().join("simit.toml"));
    assert!(!persisted.contains("nix_system_runners"), "{persisted}");
    assert!(persisted.contains("ubuntu-24.04"), "{persisted}");
}

#[test]
fn native_runner_matrices_keep_unknown_workers_on_compatible_actions() {
    for (arm_runner, checkout, upload) in [
        ("ubuntu-24.04-arm", "v7.0.1", "v7.0.2"),
        ("private-arm-worker", "v4.3.1", "v4.6.2"),
    ] {
        let temp = init_flake_only();
        fs::write(
            temp.path().join("simit.toml"),
            format!(
                r#"[ci]
platform = "github"
provider = "actions"
runtime = "nix"
nix_builds = [".#default"]
[ci.nix_system_runners]
x86_64-linux = "ubuntu-24.04"
aarch64-linux = "{arm_runner}"
[prebuild]
release_archives = true
[release.artifacts]
prebuild_binaries = true
"#
            ),
        )
        .unwrap();
        let output = simit()
            .current_dir(temp.path())
            .args(["init", "ci"])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        for path in [
            ".github/workflows/ci.yaml",
            ".github/workflows/prebuild.yaml",
        ] {
            let workflow = read(&temp.path().join(path));
            assert_yaml_parses(&workflow);
            assert!(
                workflow.contains(&simit::render::ci::github_action_ref(
                    "actions/checkout",
                    checkout
                )),
                "{path}: {workflow}"
            );
            if path.ends_with("prebuild.yaml") {
                assert!(
                    workflow.contains(&simit::render::ci::github_action_ref(
                        "actions/upload-artifact",
                        upload
                    )),
                    "{path}: {workflow}"
                );
                assert!(workflow.contains("ref: ${{ github.sha }}"));
                assert!(workflow.contains("persist-credentials: false"));
            }
        }
        assert!(
            simit()
                .current_dir(temp.path())
                .args(["init", "ci", "--check", "--diff"])
                .status()
                .unwrap()
                .success()
        );
    }
}

#[test]
fn github_required_gates_have_job_scoped_permissions() {
    let temp = init_package(true);
    fs::write(
        temp.path().join("simit.toml"),
        r#"[ci]
platform = "github"
provider = "actions"
runtime = "nix"
extra_env = { RUSTDOCFLAGS = "-D warnings", SHARED = "project" }
required_gates = [
    { id = "integration", run = "nix run .#integration", env = { SHARED = "gate" } },
    { id = "module-smoke", run = "nix build .#module-smoke" },
    { id = "native", runtime = "cargo", run = "cargo check" },
    { id = "script", runtime = "shell", run = "./check.sh" },
]
"#,
    )
    .unwrap();
    let status = simit()
        .current_dir(temp.path())
        .args(["init", "ci"])
        .status()
        .unwrap();
    assert!(status.success());
    let workflow = fs::read_to_string(temp.path().join(".github/workflows/ci.yaml")).unwrap();
    let yaml: serde_yaml::Value = serde_yaml::from_str(&workflow).unwrap();
    for (id, shared) in [
        ("gate-integration", "gate"),
        ("gate-module-smoke", "project"),
    ] {
        let job = &yaml["jobs"][id];
        assert_eq!(job["permissions"]["contents"].as_str(), Some("read"));
        assert!(job["steps"].as_sequence().is_some());
        // Gates run under the project env the release gates use; a gate's own
        // env wins on conflicts.
        assert_eq!(job["env"]["RUSTDOCFLAGS"].as_str(), Some("-D warnings"));
        assert_eq!(job["env"]["CARGO_HOME"].as_str(), Some("/tmp/.cargo"));
        assert_eq!(job["env"]["SHARED"].as_str(), Some(shared));
    }
    for (id, rust) in [("gate-native", true), ("gate-script", false)] {
        let job = serde_yaml::to_string(&yaml["jobs"][id]).unwrap();
        assert_eq!(job.contains("Install Rust"), rust, "{job}");
        assert!(!job.contains("Install Nix"), "{job}");
        assert!(!job.contains("NIX_CONFIG"), "{job}");
    }
}

#[test]
fn manual_gates_render_dispatch_only_and_stay_out_of_ci() {
    let temp = init_package(true);
    fs::write(
        temp.path().join("simit.toml"),
        r#"[ci]
platform = "github"
provider = "actions"
runtime = "nix"
manual_gates = [{ id = "boot", run = "nix run .#boot", timeout_minutes = 20 }]
"#,
    )
    .unwrap();
    fs::write(
        temp.path().join("README.md"),
        "<!-- simit:badges:start -->\n<!-- simit:badges:end -->\n",
    )
    .unwrap();
    // Regenerating and checking with manual-gates.yaml present must not
    // infer its gates back into CI.
    for check in [false, false, true] {
        let mut command = simit();
        command.current_dir(temp.path()).args(["init", "ci"]);
        if check {
            command.arg("--check");
        }
        let output = command.output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let workflows = temp.path().join(".github/workflows");
    let ci = fs::read_to_string(workflows.join("ci.yaml")).unwrap();
    assert!(!ci.contains("gate-"), "{ci}");
    let manual: serde_yaml::Value =
        serde_yaml::from_str(&fs::read_to_string(workflows.join("manual-gates.yaml")).unwrap())
            .unwrap();
    let triggers = manual["on"].as_mapping().unwrap();
    assert_eq!(triggers.len(), 1);
    assert!(triggers.contains_key("workflow_dispatch"));
    assert_eq!(manual["jobs"].as_mapping().unwrap().len(), 1);
    assert_eq!(
        manual["jobs"]["gate-boot"]["timeout-minutes"].as_u64(),
        Some(20)
    );
    let config = fs::read_to_string(temp.path().join("simit.toml")).unwrap();
    assert!(config.contains("manual_gates"), "{config}");
    let readme = fs::read_to_string(temp.path().join("README.md")).unwrap();
    assert!(readme.contains("CI-managed"), "{readme}");
}

#[test]
fn gate_runtimes_round_trip_without_changing_the_project_runtime() {
    let temp = init_package(false);
    let config = temp.path().join("simit.toml");
    fs::write(
        &config,
        r#"[ci]
platform = "github"
runtime = "cargo"
nix_setup_action_ref = "0123456789abcdef0123456789abcdef01234567"
required_gates = [
    { id = "inherited", run = "cargo test" },
    { id = "remote", runtime = "nix", run = "nix run github:caniko/simit -- --version" },
    { id = "script", runtime = "shell", run = "./check.sh", env = { MODE = "ci" } },
]
manual_gates = [{ id = "manual", runtime = "cargo", run = "cargo check" }]
"#,
    )
    .unwrap();
    for args in [&["init", "ci"][..], &["init", "ci", "--check"]] {
        let output = simit()
            .current_dir(temp.path())
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    }
    let config: toml_edit::DocumentMut = fs::read_to_string(config).unwrap().parse().unwrap();
    let required = config["ci"]["required_gates"].as_array().unwrap();
    assert!(
        !required
            .get(0)
            .unwrap()
            .as_inline_table()
            .unwrap()
            .contains_key("runtime")
    );
    for (table, index, runtime) in [
        ("required_gates", 1, "nix"),
        ("required_gates", 2, "shell"),
        ("manual_gates", 0, "cargo"),
    ] {
        let gate = config["ci"][table].as_array().unwrap().get(index).unwrap();
        assert_eq!(
            gate.as_inline_table()
                .unwrap()
                .get("runtime")
                .unwrap()
                .as_str(),
            Some(runtime)
        );
    }

    let load_jobs = |file: &str| {
        let yaml = fs::read_to_string(temp.path().join(".github/workflows").join(file)).unwrap();
        serde_yaml::from_str::<serde_yaml::Value>(&yaml).unwrap()["jobs"].clone()
    };
    let jobs = load_jobs("ci.yaml");
    let steps = |job: &str| serde_yaml::to_string(&jobs[job]["steps"]).unwrap();
    assert!(!steps("test").contains("Install Nix"));
    assert!(steps("gate-inherited").contains("Install Rust"));
    assert!(steps("gate-remote").contains(
        "caniko/simit/.github/actions/nix-setup@0123456789abcdef0123456789abcdef01234567"
    ));
    assert!(!steps("gate-remote").contains("nix develop"));
    assert!(!steps("gate-script").contains("Install Nix"));
    assert!(!steps("gate-script").contains("Install Rust"));
    assert_eq!(jobs["gate-script"]["env"]["MODE"].as_str(), Some("ci"));
    let manual = serde_yaml::to_string(&load_jobs("manual-gates.yaml")["gate-manual"]).unwrap();
    assert!(manual.contains("Install Rust"));
    assert!(!manual.contains("Install Nix"));
}

#[test]
fn gate_runtime_validation_rejects_unknown_values_and_incompatible_shared_jobs() {
    for (options, runtime, error) in [
        ("platform = 'github'", "auto", "unknown variant"),
        (
            "platform = 'forgejo'\nprovider = 'crow'",
            "nix",
            "Crow CI does not support runtime overrides for required gate `contract`",
        ),
        (
            "platform = 'forgejo'\nprovider = 'actions'",
            "nix",
            "Forgejo Cargo CI does not set up Nix",
        ),
        (
            "platform = 'github'\npublish_crates = true\npublish_strategy = 'release-plz'",
            "shell",
            "release-plz runs required gate `contract` in the shared qualify job",
        ),
    ] {
        let temp = init_package(false);
        fs::write(
            temp.path().join("simit.toml"),
            format!("[ci]\nruntime = 'cargo'\n{options}\n[[ci.required_gates]]\nid = 'contract'\nruntime = '{runtime}'\nrun = 'true'\n"),
        )
        .unwrap();
        let output = simit_with_user_config(temp.path())
            .current_dir(temp.path())
            .args(["init", "ci"])
            .output()
            .unwrap();
        assert!(!output.status.success(), "{output:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains(error),
            "{output:?}"
        );
    }
}

#[test]
fn forgejo_crate_publication_rejects_required_gates_it_cannot_run() {
    for (runtime, gate_runtime) in [("cargo", "shell"), ("cargo", "cargo"), ("nix", "nix")] {
        let temp = init_package(true);
        fs::write(
            temp.path().join("simit.toml"),
            format!(
                "[ci]\nplatform = 'forgejo'\nprovider = 'actions'\nruntime = '{runtime}'\npublish_crates = true\n[[ci.required_gates]]\nid = 'contract'\nruntime = '{gate_runtime}'\nrun = 'true'\n"
            ),
        )
        .unwrap();
        let output = simit_with_user_config(temp.path())
            .current_dir(temp.path())
            .args(["init", "ci"])
            .output()
            .unwrap();
        assert!(!output.status.success(), "{output:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr)
                .contains("Forgejo crate publication does not run required gate `contract`"),
            "{output:?}"
        );
        assert!(!temp.path().join(".forgejo/workflows").exists());
    }
}

#[test]
fn cargo_independent_lane_regeneration_preserves_flake_check_overrides() {
    let temp = init_package(true);
    fs::write(
        temp.path().join("simit.toml"),
        "[ci]\nplatform = 'github'\nruntime = 'cargo'\nindependent_lanes = true\n",
    )
    .unwrap();
    let init = |flags: &[&str]| {
        simit_with_user_config(temp.path())
            .current_dir(temp.path())
            .args(["init", "ci"])
            .args(flags)
            .output()
            .unwrap()
    };
    let output = init(&[]);
    assert!(output.status.success(), "{output:?}");

    for flag in ["--nix-flake-check=true", "--nix-flake-check=false"] {
        let output = init(&["--check", flag]);
        assert!(!output.status.success(), "{output:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        let repair = stderr.split('`').nth(1).unwrap_or_default();
        assert!(repair.starts_with("simit init ci "), "{stderr}");
        assert!(repair.split_whitespace().any(|arg| arg == flag), "{stderr}");

        let output = init(&repair.split_whitespace().skip(3).collect::<Vec<_>>());
        assert!(output.status.success(), "{output:?}");
        let output = init(&["--check"]);
        assert!(output.status.success(), "{output:?}");
    }
}

#[test]
fn manual_and_required_gates_may_share_artifact_names() {
    let temp = init_package(true);
    let gate = |table: &str, id: &str| {
        format!(
            "[[ci.{table}]]\nid = \"{id}\"\nrun = \"nix run .#{id}\"\n[ci.{table}.artifacts]\nname = \"evidence\"\npaths = [\"target/evidence/\"]\n"
        )
    };
    let config = |manual_id: &str| {
        format!(
            "[ci]\nplatform = \"github\"\nprovider = \"actions\"\nruntime = \"nix\"\n{}{}",
            gate("required_gates", "boot"),
            gate("manual_gates", manual_id)
        )
    };
    let init = |text: String| {
        fs::write(temp.path().join("simit.toml"), text).unwrap();
        simit()
            .current_dir(temp.path())
            .args(["init", "ci"])
            .output()
            .unwrap()
    };
    // Separate workflows: the shared artifact name cannot collide.
    let output = init(config("soak"));
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    // Ids still share one namespace across both lists.
    assert!(!init(config("boot")).status.success());
}

#[test]
fn required_gate_evidence_survives_failure_and_round_trips_through_publishers() {
    let temp = init_package(true);
    fs::write(
        temp.path().join("simit.toml"),
        r#"[ci]
platform = "github"
provider = "actions"
runtime = "cargo"
publish_crates = true
[[ci.required_gates]]
id = "browser"
run = "cargo test"
timeout_minutes = 60
[ci.required_gates.artifacts]
name = "browser-evidence"
paths = ["target/evidence/", "!target/evidence/private/**", ".playwright/"]
retention_days = 14
"#,
    )
    .unwrap();
    for check in [false, true] {
        let mut command = simit();
        command.current_dir(temp.path()).args(["init", "ci"]);
        if check {
            command.args(["--check", "--diff"]);
        }
        let output = command.output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    for (file, prefix, suffix) in [
        ("ci.yaml", "", ""),
        (
            "trusted-publish-crate.yaml",
            ".simit-release-source/",
            ".demo",
        ),
    ] {
        let yaml: serde_yaml::Value =
            serde_yaml::from_str(&read(&temp.path().join(".github/workflows").join(file))).unwrap();
        let steps = yaml["jobs"]
            .as_mapping()
            .unwrap()
            .values()
            .filter_map(|job| job["steps"].as_sequence())
            .find(|steps| {
                steps
                    .iter()
                    .any(|step| step["name"] == "Required gate browser")
            })
            .unwrap();
        let gate = steps
            .iter()
            .position(|step| step["name"] == "Required gate browser")
            .unwrap();
        let upload = &steps[gate + 1];
        assert_eq!(steps[gate]["id"], "simit-required-gate-browser");
        assert_eq!(steps[gate]["timeout-minutes"], 60);
        assert_eq!(
            upload["if"],
            "always() && steps.simit-required-gate-browser.outcome != '' && steps.simit-required-gate-browser.outcome != 'skipped'"
        );
        assert_eq!(upload["timeout-minutes"], 5);
        assert_eq!(upload["with"]["include-hidden-files"], true);
        assert!(
            upload["uses"]
                .as_str()
                .unwrap()
                .starts_with("actions/upload-artifact@")
        );
        assert_eq!(upload["with"]["name"], format!("browser-evidence{suffix}"));
        assert_eq!(
            upload["with"]["path"],
            format!(
                "{prefix}target/evidence/\n!{prefix}target/evidence/private/**\n{prefix}.playwright/\n"
            )
        );
        assert_eq!(upload["with"]["retention-days"], 14);
        assert!(steps[gate]["continue-on-error"].is_null());
    }
    // The tag-triggered source build only retains the immutable crate archive;
    // the trusted verifier is the one authoritative gate.
    let source: serde_yaml::Value = serde_yaml::from_str(&read(
        &temp.path().join(".github/workflows/publish-crate.yaml"),
    ))
    .unwrap();
    assert!(
        !source["jobs"]["publish"]["steps"]
            .as_sequence()
            .unwrap()
            .iter()
            .any(|step| step["name"]
                .as_str()
                .is_some_and(|name| name.starts_with("Required gate ")))
    );
    let ci: serde_yaml::Value =
        serde_yaml::from_str(&read(&temp.path().join(".github/workflows/ci.yaml"))).unwrap();
    assert_eq!(ci["jobs"]["gate-browser"]["timeout-minutes"], 75);
    let config: toml_edit::DocumentMut = read(&temp.path().join("simit.toml")).parse().unwrap();
    assert_eq!(
        config["ci"]["required_gates"][0]["artifacts"]["retention_days"].as_integer(),
        Some(14)
    );
}

#[test]
fn required_gate_source_evidence_names_do_not_alias_crate_archives() {
    for runtime in ["cargo", "nix"] {
        let temp = init_package(true);
        fs::write(temp.path().join("simit.toml"), format!("[ci]\nplatform='github'\nruntime='{runtime}'\npublish_crates=true\n[[ci.required_gates]]\nid='browser'\nrun='cargo test'\n[ci.required_gates.artifacts]\nname='simit-crate-demo-1'\npaths=['target/evidence/']\n")).unwrap();
        let output = simit()
            .current_dir(temp.path())
            .args(["init", "ci"])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        // The tag-triggered source build retains only the immutable crate
        // archive; the gates run in the trusted verifier.
        let workflow: serde_yaml::Value = serde_yaml::from_str(&read(
            &temp.path().join(".github/workflows/publish-crate.yaml"),
        ))
        .unwrap();
        let steps = workflow["jobs"]["publish"]["steps"].as_sequence().unwrap();
        let uploads = steps
            .iter()
            .filter_map(|step| step["with"]["name"].as_str())
            .collect::<Vec<_>>();
        assert_eq!(uploads, ["simit-crate-demo-${{ github.run_attempt }}"]);
        assert!(
            !steps
                .iter()
                .any(|step| step["name"] == "Retain required gate evidence")
        );
        let trusted: serde_yaml::Value = serde_yaml::from_str(&read(
            &temp
                .path()
                .join(".github/workflows/trusted-publish-crate.yaml"),
        ))
        .unwrap();
        let upload = trusted["jobs"]["verify-demo"]["steps"]
            .as_sequence()
            .unwrap()
            .last()
            .unwrap();
        assert_eq!(upload["with"]["name"], "simit-crate-demo-1.demo");
    }
}

#[test]
fn trusted_gate_artifact_paths_preserve_runner_absolute_syntax() {
    let temp = init_package(true);
    let paths = [
        "target/evidence/",
        "!target/evidence/private/**",
        "${{ runner.temp }}/evidence",
        "!${{ runner.temp }}/private/**",
        "${{ github.workspace }}/evidence",
        "target/${{ format('env-{0}', vars.env) }}/evidence",
        "/var/evidence/",
        "~/evidence/",
        r"C:\evidence\",
        "C:/evidence/",
        r"\\server\evidence\",
        r"C:relative\evidence",
    ];
    let paths = toml_edit::Value::Array(paths.into_iter().collect());
    fs::write(temp.path().join("simit.toml"), format!("[ci]\nplatform='github'\nruntime='cargo'\npublish_crates=true\n[[ci.required_gates]]\nid='browser'\nrun='cargo test'\n[ci.required_gates.artifacts]\nname='evidence'\npaths={paths}\n")).unwrap();
    let output = simit()
        .current_dir(temp.path())
        .args(["init", "ci"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let workflow: serde_yaml::Value = serde_yaml::from_str(&read(
        &temp
            .path()
            .join(".github/workflows/trusted-publish-crate.yaml"),
    ))
    .unwrap();
    let steps = workflow["jobs"]["verify-demo"]["steps"]
        .as_sequence()
        .unwrap();
    let upload = steps
        .iter()
        .find(|step| step["name"] == "Retain required gate evidence")
        .unwrap();
    assert_eq!(upload["with"]["include-hidden-files"], true);
    assert_eq!(
        upload["with"]["path"],
        concat!(
            ".simit-release-source/target/evidence/\n",
            "!.simit-release-source/target/evidence/private/**\n",
            "${{ runner.temp }}/evidence\n!${{ runner.temp }}/private/**\n",
            "${{ github.workspace }}/evidence\n",
            ".simit-release-source/target/${{ format('env-{0}', vars.env) }}/evidence\n",
            "/var/evidence/\n~/evidence/\n",
            "C:\\evidence\\\nC:/evidence/\n\\\\server\\evidence\\\n",
            ".simit-release-source/C:relative\\evidence\n",
        )
    );
}

#[test]
fn required_gate_artifacts_reject_invalid_or_unsupported_configuration() {
    for (platform, artifacts) in [
        ("forgejo", "name='evidence'\npaths=['target/evidence']"),
        ("github", "name=''\npaths=['target/evidence']"),
        ("github", "name=' evidence'\npaths=['target/evidence']"),
        ("github", "name='evidence '\npaths=['target/evidence']"),
        (
            "github",
            "name='\u{feff}evidence'\npaths=['target/evidence']",
        ),
        ("github", "name='evidence'\npaths=[' target/evidence']"),
        ("github", "name='evidence'\npaths=['target/evidence ']"),
        (
            "github",
            "name='evidence'\npaths=['\u{feff}target/evidence']",
        ),
        ("github", "name='evidence'\npaths=[]"),
        (
            "github",
            "name='evidence'\npaths=[\"target/evidence\\nother\"]",
        ),
        (
            "github",
            "name='evidence'\npaths=['target/evidence']\nretention_days=0",
        ),
        (
            "github",
            "name='evidence'\npaths=['target/evidence']\nretention_days=91",
        ),
    ] {
        let temp = init_package(true);
        fs::write(temp.path().join("simit.toml"), format!("[ci]\nplatform='{platform}'\nprovider='actions'\n[[ci.required_gates]]\nid='browser'\nrun='cargo test'\n[ci.required_gates.artifacts]\n{artifacts}\n")).unwrap();
        let output = simit()
            .current_dir(temp.path())
            .args(["init", "ci"])
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("artifact"),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(!temp.path().join(".github/workflows/ci.yaml").exists());
    }
}

#[test]
fn required_gate_artifacts_reject_step_environment_expressions() {
    for expression in [
        "${{ env.EVIDENCE_DIR }}",
        "${{ ENV['EVIDENCE_DIR'] }}",
        "${{ toJSON(env) }}",
        "${{ format('}}{0}', env.EVIDENCE_DIR) }}",
        "${{ format('${{}}{0}', env.EVIDENCE_DIR) }}",
    ] {
        for field in ["name", "paths"] {
            let temp = init_package(true);
            let (name, path) = if field == "name" {
                (expression, "target/evidence/")
            } else {
                ("evidence", expression)
            };
            fs::write(temp.path().join("simit.toml"), format!("[ci]\nplatform='github'\nruntime='cargo'\n[[ci.required_gates]]\nid='browser'\nrun='false'\nenv={{EVIDENCE_DIR='target/evidence/'}}\n[ci.required_gates.artifacts]\nname={}\npaths=[{}]\n", toml_edit::Value::from(name), toml_edit::Value::from(path))).unwrap();
            let output = simit()
                .current_dir(temp.path())
                .args(["init", "ci"])
                .output()
                .unwrap();
            assert!(
                !output.status.success(),
                "{field}: {expression}: {output:?}"
            );
            assert!(
                String::from_utf8_lossy(&output.stderr)
                    .contains("artifact expressions must not reference env"),
                "{output:?}"
            );
            assert!(!temp.path().join(".github/workflows/ci.yaml").exists());
        }
    }
}

#[test]
fn required_gate_artifacts_use_the_effective_cli_backend() {
    for configured in ["", "platform='forgejo'\nprovider='crow'\n"] {
        let temp = init_package(true);
        fs::write(temp.path().join("simit.toml"), format!("[ci]\n{configured}runtime='cargo'\nrunner='ubuntu-24.04'\n[[ci.required_gates]]\nid='browser'\nrun='false'\n[ci.required_gates.artifacts]\nname='evidence'\npaths=['target/evidence']\n")).unwrap();
        let output = simit()
            .current_dir(temp.path())
            .args([
                "init",
                "ci",
                "--platform",
                "github",
                "--ci-provider",
                "actions",
            ])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(temp.path().join(".github/workflows/ci.yaml").exists());
    }
}

#[test]
fn required_gate_artifact_upload_matches_the_ci_runner() {
    for (runner, version) in [("ubuntu-24.04", "v7.0.2"), ("private-linux", "v4.6.2")] {
        let temp = init_package(true);
        fs::write(temp.path().join("simit.toml"), format!("[ci]\nplatform='github'\nruntime='cargo'\nrunner='{runner}'\n[[ci.required_gates]]\nid='browser'\nrun='false'\n[ci.required_gates.artifacts]\nname='evidence'\npaths=['target/evidence']\n")).unwrap();
        let output = simit()
            .current_dir(temp.path())
            .args(["init", "ci"])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let workflow = read(&temp.path().join(".github/workflows/ci.yaml"));
        assert!(
            workflow.contains(&simit::render::ci::github_action_ref(
                "actions/upload-artifact",
                version
            )),
            "{workflow}"
        );
    }
}

#[test]
fn required_gate_artifact_timeouts_reserve_setup_and_upload_budget() {
    for (timeout, accepted) in [(345, true), (346, false), (360, false)] {
        let temp = init_package(true);
        fs::write(temp.path().join("simit.toml"), format!("[ci]\nplatform='github'\nruntime='cargo'\nrunner='ubuntu-24.04'\n[[ci.required_gates]]\nid='browser'\nrun='false'\ntimeout_minutes={timeout}\n[ci.required_gates.artifacts]\nname='evidence'\npaths=['target/evidence']\n")).unwrap();
        let output = simit()
            .current_dir(temp.path())
            .args(["init", "ci"])
            .output()
            .unwrap();
        assert_eq!(output.status.success(), accepted, "{timeout}: {output:?}");
        if accepted {
            let yaml: serde_yaml::Value =
                serde_yaml::from_str(&read(&temp.path().join(".github/workflows/ci.yaml")))
                    .unwrap();
            assert_eq!(yaml["jobs"]["gate-browser"]["timeout-minutes"], 360);
        }
    }
}

fn init_flake_only() -> TempDir {
    let temp = TempDir::new().unwrap();
    fs::write(
        temp.path().join("flake.nix"),
        "{ outputs = { self }: {}; }\n",
    )
    .unwrap();
    temp
}

#[test]
fn rust_provider_migrations_reconcile_all_generated_ci_outputs() {
    let temp = init_package(true);
    fs::write(
        temp.path().join("simit.toml"),
        "[ci]\nprovider = \"crow\"\nplatform = \"forgejo\"\nruntime = \"nix\"\nrunner = \"atlas-nix-trusted\"\n",
    )
    .unwrap();
    assert!(
        simit_with_user_config(temp.path())
            .current_dir(temp.path())
            .args(["init", "ci"])
            .status()
            .unwrap()
            .success()
    );
    for name in ["pages.yaml", "publish-crate.yaml", "release.yml"] {
        fs::write(
            temp.path().join(".crow").join(name),
            format!(
                "{}\nname: retained\n",
                simit::render::ci::GENERATED_WORKFLOW_MARKER
            ),
        )
        .unwrap();
    }
    fs::write(
        temp.path().join(".crow/build-operator.yaml"),
        "name: handwritten\n",
    )
    .unwrap();

    for args in [
        vec![
            "init",
            "ci",
            "--platform",
            "github",
            "--ci-provider",
            "actions",
            "--runner",
            "ubuntu-24.04",
        ],
        vec![
            "init",
            "ci",
            "--platform",
            "forgejo",
            "--ci-provider",
            "crow",
            "--runner",
            "atlas-nix-trusted",
        ],
    ] {
        let output = simit_with_user_config(temp.path())
            .current_dir(temp.path())
            .args(&args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let checked = simit_with_user_config(temp.path())
            .current_dir(temp.path())
            .args(&args)
            .arg("--check")
            .output()
            .unwrap();
        assert!(
            checked.status.success(),
            "{}",
            String::from_utf8_lossy(&checked.stderr)
        );
        assert_eq!(
            simit::registry::audit_ci(temp.path()).unwrap().status,
            simit::registry::FeatureStatus::ManagedExtra
        );
    }
    assert!(temp.path().join(".crow/release.yml").exists());
    assert!(temp.path().join(".crow/build-operator.yaml").exists());
    assert!(!temp.path().join(".github/workflows/ci.yaml").exists());
}

#[test]
fn python_default_ci_builds_treefmt_check() {
    let temp = init_python_project();
    fs::remove_file(temp.path().join("simit.toml")).unwrap();
    fs::remove_file(temp.path().join("flake.nix")).unwrap();
    assert!(
        simit()
            .current_dir(temp.path())
            .args(["init", "flake"])
            .status()
            .unwrap()
            .success()
    );
    let output = simit()
        .current_dir(temp.path())
        .args(["init", "ci", "--platform", "github", "--runtime", "nix"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let workflow = fs::read_to_string(temp.path().join(".github/workflows/ci.yaml")).unwrap();
    assert!(workflow.contains("checks.x86_64-linux.formatting"));
    assert!(!workflow.contains("checks.x86_64-linux.uv-format"));
    let output = simit()
        .current_dir(temp.path())
        .args([
            "init",
            "ci",
            "--platform",
            "forgejo",
            "--ci-provider",
            "crow",
            "--runtime",
            "nix",
            "--runner",
            "atlas-nix-trusted",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let workflow = fs::read_to_string(temp.path().join(".crow/ci.yaml")).unwrap();
    assert!(workflow.contains("checks.x86_64-linux.formatting"));
    assert!(!workflow.contains("checks.x86_64-linux.uv-format"));
}

fn init_python_project() -> TempDir {
    let temp = TempDir::new().unwrap();
    let root = temp.path();
    fs::write(
        root.join("pyproject.toml"),
        r#"[project]
name = "py-demo"
version = "0.1.0"

[project.scripts]
py-demo = "py_demo:main"

[project.optional-dependencies]
cpu = ["pytest"]

[dependency-groups]
dev = ["mypy", "pytest", "ruff"]
"#,
    )
    .unwrap();
    fs::write(root.join("uv.lock"), "").unwrap();
    fs::write(
        root.join("flake.nix"),
        r#"{
  inputs.py-harbor.url = "git+https://github.com/caniko/harbor-py.git";
  outputs = { self, py-harbor, ... }: {
    checks.x86_64-linux.offline-tests = {};
    checks.x86_64-linux.typecheck = {};
  };
}
"#,
    )
    .unwrap();
    fs::write(
        root.join("simit.toml"),
        r#"[flake]
scope = "full"
mode = "custom"
backend = "py-harbor"

[flake.expected_outputs]
checks = ["offline-tests", "typecheck"]

[ci]
runtime = "nix"
"#,
    )
    .unwrap();
    temp
}

fn init_workspace_fixture() -> TempDir {
    let temp = TempDir::new().unwrap();
    copy_dir(Path::new("tests/fixtures/workspace-ci"), temp.path());
    temp
}

fn init_diverging_workspace_fixture() -> TempDir {
    let temp = TempDir::new().unwrap();
    copy_dir(
        Path::new("tests/fixtures/workspace-ci-diverging"),
        temp.path(),
    );
    temp
}

fn copy_dir(source: &Path, destination: &Path) {
    fs::create_dir_all(destination).unwrap();
    for entry in fs::read_dir(source).unwrap() {
        let entry = entry.unwrap();
        let source_path = entry.path();
        let destination_path = destination.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&source_path, &destination_path);
        } else {
            fs::copy(&source_path, &destination_path).unwrap();
        }
    }
}

fn write_chocolatey_config(root: &Path) {
    fs::write(
        root.join("simit.toml"),
        r#"[chocolatey]
authors = "Example Maintainers"
description = "demo binary"
project_url = "https://example.com/demo"
download_repo = "foo/demo"
"#,
    )
    .unwrap();
}

fn write_scoop_config(root: &Path) {
    fs::write(
        root.join("simit.toml"),
        r#"[scoop]
bucket_url = "https://example.com/scoop-demo.git"
description = "demo binary"
homepage = "https://example.com/demo"
license = "MIT"
download_repo = "foo/demo"
"#,
    )
    .unwrap();
}

fn write_windows_packager_config(root: &Path) {
    fs::write(
        root.join("simit.toml"),
        r#"[chocolatey]
authors = "Example Maintainers"
description = "demo binary"
project_url = "https://example.com/demo"
download_repo = "foo/demo"

[scoop]
bucket_url = "https://example.com/scoop-demo.git"
description = "demo binary"
homepage = "https://example.com/demo"
license = "MIT"
download_repo = "foo/demo"
"#,
    )
    .unwrap();
}

fn write_release_smoke_config(root: &Path) {
    fs::write(
        root.join("simit.toml"),
        r#"[release.smoke]
command = "nix run .#release-smoke --"
"#,
    )
    .unwrap();
}

fn write_ci_customization_config(root: &Path) {
    fs::write(
        root.join("simit.toml"),
        r#"[ci]
extra_setup = [
  "apt-get update && apt-get install -y --no-install-recommends postgresql-client"
]
extra_env = { SKILLNET_TEST_PG_URL = "${{ secrets.SKILLNET_TEST_PG_URL }}" }
required_secrets = ["SKILLNET_TEST_PG_URL"]
required_env = ["VSCE_PAT_FILE", "OVSX_PAT_FILE"]
"#,
    )
    .unwrap();
}

fn write_user_runner_config(root: &Path) {
    let config_dir = root.join(".xdg/simit");
    fs::create_dir_all(&config_dir).unwrap();
    fs::write(
        config_dir.join("config.toml"),
        r#"[ci.runners.atlas]
platform = "forgejo"
labels = ["atlas"]
os = "linux"
arch = "x86_64"
runtimes = ["cargo", "nix"]
trusted = true

[ci.runners.windows_atlas]
platform = "forgejo"
labels = ["windows-atlas"]
os = "windows"
arch = "x86_64"
runtimes = ["cargo"]

[ci.defaults.forgejo]
cargo = "atlas"
nix = "atlas"
release = "atlas"
windows = "windows_atlas"
"#,
    )
    .unwrap();
}

fn write_user_runner_config_with_omnix_ref(root: &Path) {
    let config_dir = root.join(".xdg/simit");
    fs::create_dir_all(&config_dir).unwrap();
    fs::write(
        config_dir.join("config.toml"),
        r#"[ci.runners.atlas]
platform = "forgejo"
labels = ["atlas"]
os = "linux"
arch = "x86_64"
runtimes = ["cargo", "nix"]
trusted = true

[ci.runners.windows_atlas]
platform = "forgejo"
labels = ["windows-atlas"]
os = "windows"
arch = "x86_64"
runtimes = ["cargo"]

[ci.defaults.forgejo]
cargo = "atlas"
nix = "atlas"
release = "atlas"
windows = "windows_atlas"

[ci.tools.omnix]
ref = "github:user/pin/v3"
"#,
    )
    .unwrap();
}

fn simit_with_user_config(root: &Path) -> Command {
    write_user_runner_config(root);
    let mut command = simit();
    command.env("XDG_CONFIG_HOME", root.join(".xdg"));
    command
}

fn simit_with_multilabel_user_config(root: &Path) -> Command {
    let config_dir = root.join(".xdg/simit");
    fs::create_dir_all(&config_dir).unwrap();
    fs::write(
        config_dir.join("config.toml"),
        r#"[ci.runners.atlas]
platform = "forgejo"
labels = ["self-hosted", "atlas"]
os = "linux"
arch = "x86_64"
runtimes = ["cargo", "nix"]
trusted = true

[ci.defaults.forgejo]
cargo = "atlas"
nix = "atlas"
release = "atlas"
"#,
    )
    .unwrap();
    let mut command = simit();
    command.env("XDG_CONFIG_HOME", root.join(".xdg"));
    command
}

fn simit_with_split_runtime_user_config(root: &Path) -> Command {
    let config_dir = root.join(".xdg/simit");
    fs::create_dir_all(&config_dir).unwrap();
    fs::write(
        config_dir.join("config.toml"),
        r#"[ci.runners.atlas]
platform = "forgejo"
labels = ["atlas"]
os = "linux"
arch = "x86_64"
runtimes = ["cargo"]
trusted = true

[ci.runners.atlas_nix]
platform = "forgejo"
labels = ["atlas-nix-trusted"]
os = "linux"
arch = "x86_64"
runtimes = ["nix"]
trusted = true

[ci.defaults.forgejo]
cargo = "atlas"
nix = "atlas_nix"
release = "atlas"
"#,
    )
    .unwrap();
    let mut command = simit();
    command.env("XDG_CONFIG_HOME", root.join(".xdg"));
    command
}

fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap_or_else(|err| panic!("reading {}: {err}", path.display()))
}

fn assert_yaml_parses(text: &str) {
    serde_yaml::from_str::<serde_yaml::Value>(text).unwrap();
}

fn assert_all_branch_push_trigger(workflow: &str) {
    assert!(workflow.contains("branches: [\"**\"]"));
    assert!(workflow.contains("tags-ignore: [\"**\"]"));
    assert!(!workflow.contains("branches: [trunk]"));
}

fn assert_homebrew_run_block_indentation(workflow: &str) {
    let mut in_homebrew_step = false;
    let mut in_run_block = false;
    let mut saw_script_line = false;

    for line in workflow.lines() {
        if line == "      - name: Publish Homebrew tap" {
            in_homebrew_step = true;
            continue;
        }
        if in_homebrew_step && line == "        run: |" {
            in_run_block = true;
            continue;
        }
        if in_run_block && line.starts_with("      - name: ") {
            break;
        }
        if in_run_block && !line.is_empty() {
            assert!(
                line.starts_with("          "),
                "Homebrew run block line is under-indented: {line:?}"
            );
            saw_script_line = true;
        }
    }

    assert!(saw_script_line, "Homebrew run block was not found");
}

fn assert_release_integrity_steps(workflow: &str) {
    assert!(workflow.contains("keys/maintainers.gpg"));
    assert!(workflow.contains("git verify-tag \"$tag\""));
    assert!(workflow.contains("keys/minisign.pub"));
    assert!(workflow.contains("MINISIGN_SECRET_KEY: ${{ secrets.MINISIGN_SECRET_KEY }}"));
    assert!(workflow.contains("MINISIGN_PASSWORD: ${{ secrets.MINISIGN_PASSWORD }}"));
    assert!(workflow.contains("COSIGN_PRIVATE_KEY: ${{ secrets.COSIGN_PRIVATE_KEY }}"));
    assert!(workflow.contains("release/SHA256SUMS.txt.minisig"));
    assert!(workflow.contains("jq -er '.value' > \"$oidc_token\""));
    assert!(
        workflow.contains("cosign sign-blob --yes --identity-token \"$(cat \"$oidc_token\")\"")
    );
    assert!(
        workflow.contains("cosign attest-blob --yes --identity-token \"$(cat \"$oidc_token\")\"")
    );
    assert!(workflow.contains("--type slsaprovenance1"));
    assert!(!workflow.contains("--output-attestation"));
    assert!(workflow.contains("--bundle \"${file}.intoto.bundle\""));
    assert!(
        workflow
            .contains("::error::keyless Sigstore failed and COSIGN_PRIVATE_KEY is unset for $file")
    );
    assert!(workflow.contains("COSIGN_PRIVATE_KEY fallback"));
}

fn assert_maintainer_key_written(root: &Path) {
    let key = read(&root.join("keys/maintainers.gpg"));
    assert!(key.contains("PGP PUBLIC KEY BLOCK") || !key.is_empty());
}

#[test]
fn generates_forgejo_nix_workflows() {
    let temp = init_package(true);

    let status = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args([
            "init",
            "ci",
            "--platform",
            "forgejo",
            "--runtime",
            "nix",
            "--publish-crates",
        ])
        .status()
        .unwrap();
    assert!(status.success());

    let ci = read(&temp.path().join(".forgejo/workflows/ci.yaml"));
    assert_all_branch_push_trigger(&ci);
    assert!(ci.contains("runs-on: atlas"));
    assert!(ci.contains("NIX_CONFIG: \"experimental-features = nix-command flakes\""));
    assert!(ci.contains("XDG_CACHE_HOME: \"/tmp/.cache\""));
    assert!(ci.contains("CARGO_HOME: \"/tmp/.cargo\""));
    assert!(ci.contains("run: echo \"$CARGO_HOME/bin\" >> \"$GITHUB_PATH\""));
    assert!(ci.contains("group: ${{ github.workflow_ref }}-${{ github.ref }}"));
    assert!(ci.contains("uses: https://code.forgejo.org/actions/checkout@34e114876b0b11c390a56381ad16ebd13914f8d5 # v4.3.1"));
    assert!(!ci.contains("pull_request:"));
    assert!(!ci.contains("uses: https://github.com/cachix/install-nix-action@v31"));
    assert!(!ci.contains("uses: https://github.com/Swatinem/rust-cache@v2"));
    assert!(!ci.contains("path: ~/.cargo/bin"));
    assert!(!ci.contains("command -v cargo-nextest"));
    assert!(ci.contains("run: nix flake check"));
    assert!(ci.contains(
        "run: nix develop -c cargo clippy --all-targets --all-features -- --deny warnings"
    ));

    let publish = read(&temp.path().join(".forgejo/workflows/publish-crate.yaml"));
    assert!(publish.contains("runs-on: atlas"));
    assert!(publish.contains("NIX_CONFIG: \"experimental-features = nix-command flakes\""));
    assert!(publish.contains("XDG_CACHE_HOME: \"/tmp/.cache\""));
    assert!(publish.contains("CARGO_HOME: \"/tmp/.cargo\""));
    assert!(publish.contains("run: echo \"$CARGO_HOME/bin\" >> \"$GITHUB_PATH\""));
    assert!(!publish.contains("uses: https://github.com/cachix/install-nix-action@v31"));
    assert!(!publish.contains("uses: https://github.com/Swatinem/rust-cache@v2"));
    assert!(!publish.contains("path: ~/.cargo/bin"));
    assert!(!publish.contains("command -v cargo-nextest"));
    assert!(publish.contains("simit changelog release <version>"));
    assert!(!publish.contains("  push:\n    tags:\n"));
    assert!(publish.contains("  workflow_dispatch:\n"));
    assert!(publish.contains("grep -Eq '^[0-9]+\\.[0-9]+\\.[0-9]+$'"));
    assert!(publish.contains("keys/maintainers.gpg"));
    assert!(publish.contains("git verify-tag \"$tag\""));
    assert!(
        publish.contains(r"$(cargo pkgid -p demo | awk -F'[#@]' 'NF > 1 {print $NF}' | tail -n 1")
    );
    assert!(!publish.contains("inputs:\n"));
    assert!(publish.contains("CRATES_IO_API_TOKEN: ${{ secrets.CRATES_IO_API_TOKEN }}"));
    assert!(publish.contains("CRATES_IO_API_TOKEN is required"));
    assert!(publish.contains("export CARGO_REGISTRY_TOKEN="));
    assert!(publish.contains("https://crates.io/api/v1/crates/${crate_name}/${version}"));
    assert!(publish.contains("checksum matches; resuming (already published)"));
    assert!(publish.contains("invalid, mismatched or yanked registry version"));
    assert!(!publish.contains("cargo login"));
    assert_maintainer_key_written(temp.path());
}

#[test]
fn github_ci_generates_declared_nix_installable_matrix() {
    let temp = init_package(true);
    fs::write(
        temp.path().join("simit.toml"),
        r#"[ci]
platform = "github"
provider = "actions"
runtime = "nix"
nix_builds = [".#oci-api", ".#oci-etl"]
extra_setup = ["echo prepare-runner"]
"#,
    )
    .unwrap();
    let status = simit()
        .current_dir(temp.path())
        .args([
            "init",
            "ci",
            "--platform",
            "github",
            "--ci-provider",
            "actions",
        ])
        .status()
        .unwrap();
    assert!(status.success());

    let workflow = read(&temp.path().join(".github/workflows/nix-builds.yaml"));
    assert_yaml_parses(&workflow);
    assert!(workflow.contains("permissions:\n  contents: read"));
    assert!(
        workflow
            .contains("group: ${{ github.workflow_ref }}-${{ github.event_name }}-${{ github.head_ref || github.ref_name }}")
    );
    assert!(workflow.contains("runs-on: ubuntu-latest"));
    assert!(workflow.contains("fail-fast: false"));
    assert!(workflow.contains("max-parallel: 2"));
    assert!(workflow.contains("- \".#oci-api\""));
    assert!(workflow.contains("- \".#oci-etl\""));
    assert!(workflow.contains("run: nix build --no-link \"$INSTALLABLE\""));
    assert!(workflow.contains("run: echo prepare-runner"));
    assert!(!workflow.contains("secrets."));
}

#[test]
fn github_nix_only_uses_native_system_runner_matrix() {
    let temp = init_flake_only();
    fs::write(
        temp.path().join("simit.toml"),
        r#"[ci]
provider = "actions"
platform = "github"
runtime = "nix"

[ci.nix_system_runners]
"aarch64-darwin" = "macos-15"
"aarch64-linux" = "ubuntu-24.04-arm"
"x86_64-linux" = "ubuntu-24.04"
"#,
    )
    .unwrap();

    let status = simit()
        .current_dir(temp.path())
        .args(["init", "ci", "--platform", "github", "--runtime", "nix"])
        .status()
        .unwrap();
    assert!(status.success());

    let workflow = read(&temp.path().join(".github/workflows/ci.yaml"));
    assert_yaml_parses(&workflow);
    let parsed: serde_yaml::Value = serde_yaml::from_str(&workflow).unwrap();
    assert_eq!(parsed["permissions"]["contents"], "read");
    let group = parsed["concurrency"]["group"].as_str().unwrap();
    let resolve = |head_repository: Option<&str>,
                   head_branch: Option<&str>,
                   repository: &str,
                   branch: &str| {
        let resolved = group
            .replace("${{ github.workflow_ref }}", "owner/project/.github/workflows/ci.yaml")
            .replace("${{ github.event_name }}", if head_branch.is_some() { "pull_request" } else { "push" })
            .replace(
                "${{ github.event.pull_request.head.repo.full_name || github.repository }}",
                head_repository.unwrap_or(repository),
            )
            .replace(
                "${{ github.ref_type == 'tag' && github.ref || format('refs/heads/{0}', github.event.pull_request.head.ref || github.ref_name) }}",
                &format!("refs/heads/{}", head_branch.unwrap_or(branch)),
            );
        assert!(!resolved.contains("${{"), "unrecognized group: {resolved}");
        resolved
    };
    let push = resolve(None, None, "owner/project", "feature");
    let same_repository_pr = resolve(
        Some("owner/project"),
        Some("feature"),
        "owner/project",
        "1/merge",
    );
    let first_fork = resolve(
        Some("alice/project"),
        Some("feature"),
        "owner/project",
        "2/merge",
    );
    let second_fork = resolve(
        Some("bob/project"),
        Some("feature"),
        "owner/project",
        "3/merge",
    );
    assert_ne!(
        first_fork, second_fork,
        "unrelated forks must not cancel each other"
    );
    assert_ne!(
        push, first_fork,
        "fork PRs must not cancel repository pushes"
    );
    assert_ne!(push, same_repository_pr);
    assert_ne!(push, resolve(None, None, "owner/project", "other-feature"));
    assert_eq!(parsed["concurrency"]["cancel-in-progress"], true);
    assert_eq!(parsed["jobs"]["flake-check"]["strategy"]["max-parallel"], 2);
    assert_eq!(parsed["jobs"]["flake-check"]["timeout-minutes"], 60);
    assert!(workflow.contains("- system: aarch64-darwin\n            runner: macos-15"));
    assert!(workflow.contains("- system: aarch64-linux\n            runner: ubuntu-24.04-arm"));
    assert!(workflow.contains("- system: x86_64-linux\n            runner: ubuntu-24.04"));
    assert!(workflow.contains("runs-on: ${{ matrix.runner }}"));
    assert!(workflow.contains(
        "nix eval --impure --raw --expr builtins.currentSystem)\" = \"${{ matrix.system }}\""
    ));
    assert!(
        workflow
            .contains("nix flake check --no-update-lock-file --max-jobs 1 --cores 2 --system \"${{ matrix.system }}\"")
    );
    assert!(!workflow.contains("--all-systems"));

    let check = simit()
        .current_dir(temp.path())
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
        .status()
        .unwrap();
    assert!(check.success());
    assert!(
        simit()
            .current_dir(temp.path())
            .args(["init", "ci", "--platform", "github", "--runtime", "nix"])
            .status()
            .unwrap()
            .success()
    );
    assert_eq!(
        workflow,
        read(&temp.path().join(".github/workflows/ci.yaml"))
    );
    assert_eq!(
        simit::registry::audit_ci(temp.path()).unwrap().status,
        simit::registry::FeatureStatus::Managed
    );
}

#[test]
fn github_prebuild_push_branches_filter_only_branch_pushes() {
    let temp = init_flake_only();
    fs::write(
        temp.path().join("simit.toml"),
        r#"[prebuild]
push_branches = ["trunk"]

[prebuild.system_runners]
"x86_64-linux" = "ubuntu-24.04"

[ci]
provider = "actions"
platform = "github"
runtime = "nix"
nix_builds = [".#server"]
"#,
    )
    .unwrap();
    let status = simit()
        .current_dir(temp.path())
        .args(["init", "ci", "--platform", "github", "--runtime", "nix"])
        .status()
        .unwrap();
    assert!(status.success());
    let workflow = read(&temp.path().join(".github/workflows/prebuild.yaml"));
    assert_yaml_parses(&workflow);
    let yaml: serde_yaml::Value = serde_yaml::from_str(&workflow).unwrap();
    let on = &yaml["on"];
    // The configured filter plus the updater's maintenance refs, nothing else.
    assert_eq!(
        on["push"]["branches"],
        serde_yaml::to_value(["trunk", "simit/update/**"]).unwrap()
    );
    assert_eq!(on["push"]["tags-ignore"][0].as_str(), Some("**"));
    assert!(on.get("pull_request").is_some());
    // No release target or release archives: nothing calls a release entry.
    assert!(on.get("workflow_call").is_none());
}

#[test]
fn github_prebuild_without_release_omits_reusable_release_entry() {
    let attic = r#"
[release.attic]
cache = "demo"
url = "https://attic.example"
token_name = "demo"
token_secret = "ATTIC_TOKEN"
"#;
    let base = format!(
        r#"[prebuild]
publish_attic = true
attic_app = ".#push-flake-inputs"
nix_builds = [".#server"]

[prebuild.system_runners]
"x86_64-linux" = "ubuntu-24.04"

[ci]
provider = "crow"
platform = "forgejo"
runtime = "nix"
{attic}"#
    );
    let render = |config: &str| {
        let temp = init_flake_only();
        fs::write(temp.path().join("simit.toml"), config).unwrap();
        let status = simit()
            .current_dir(temp.path())
            .args([
                "init",
                "ci",
                "--prebuild-only",
                "--platform",
                "github",
                "--ci-provider",
                "actions",
                "--runtime",
                "nix",
            ])
            .status()
            .unwrap();
        assert!(status.success());
        read(&temp.path().join(".github/workflows/prebuild.yaml"))
    };

    // Publish-only: no caller, so no changelog/keyring gate and no reusable
    // secret indirection; trunk pushes read the repository secret directly.
    let workflow = render(&base);
    assert_yaml_parses(&workflow);
    let yaml: serde_yaml::Value = serde_yaml::from_str(&workflow).unwrap();
    assert!(yaml["on"].get("workflow_call").is_none());
    assert!(!workflow.contains("inputs.release"), "{workflow}");
    assert!(!workflow.contains("Validate tag"));
    assert!(!workflow.contains("CHANGELOG.md"));
    assert!(!workflow.contains("maintainers.gpg"));
    assert!(workflow.contains("ATTIC_TOKEN: ${{ secrets.ATTIC_TOKEN }}"));
    assert!(workflow.contains("nix run '.#push-flake-inputs'"));

    // A GitHub release target calls the entry with `attic_token`; direct
    // push runs still fall back to the repository secret.
    let workflow = render(&format!(
        "{base}\n[release.github]\nrepo = \"example/demo\"\n"
    ));
    assert_yaml_parses(&workflow);
    let yaml: serde_yaml::Value = serde_yaml::from_str(&workflow).unwrap();
    assert!(yaml["on"]["workflow_call"]["inputs"]["release"].is_mapping());
    assert!(workflow.contains("Validate tag"));
    assert!(workflow.contains("ATTIC_TOKEN: ${{ secrets.attic_token || secrets.ATTIC_TOKEN }}"));
}

#[test]
fn nix_setup_action_wraps_only_the_current_installer() {
    let action = include_str!("../.github/actions/nix-setup/action.yml");
    let yaml: serde_yaml::Value = serde_yaml::from_str(action).unwrap();
    let pinned = simit::render::ci::github_action_ref(
        "cachix/install-nix-action",
        simit::render::ci::INSTALL_NIX_ACTION_VERSION,
    );
    assert!(action.contains(&pinned));
    assert_eq!(yaml["runs"]["using"].as_str(), Some("composite"));
    assert_eq!(yaml["inputs"].as_mapping().unwrap().len(), 3);
    let steps = yaml["runs"]["steps"].as_sequence().unwrap();
    assert_eq!(steps.len(), 1);
    assert_eq!(steps[0].as_mapping().unwrap().len(), 2);
    assert_eq!(
        steps[0]["uses"].as_str(),
        Some(pinned.split_once(" # ").unwrap().0)
    );
    assert_eq!(steps[0]["with"].as_mapping().unwrap().len(), 3);
    for input in ["extra_nix_config", "install_url", "nix_path"] {
        assert_eq!(yaml["inputs"][input]["required"].as_bool(), Some(false));
        assert_eq!(
            steps[0]["with"][input].as_str(),
            Some(format!("${{{{ inputs.{input} }}}}").as_str())
        );
    }
}

#[test]
fn nix_setup_action_changes_only_installer_refs() {
    const SHA: &str = "0123456789abcdef0123456789abcdef01234567";
    const CONFIG: &str = r#"[ci]
platform = "github"
provider = "actions"
runtime = "nix"
runner = "ubuntu-24.04"
nix_builds = [".#demo", ".#checks.x86_64-linux.demo"]
required_gates = [{ id = "generated-parity", run = "true" }]

[ci.nix_build]
capture_results = true

[ci.custody]
repository = "example/demo"
status_context = "demo/custody"
producer_attempt = 1

[ci.custody.producers.CI]
workflow = ".github/workflows/ci.yaml"
jobs = ["test", "gate-generated-parity"]

[prebuild]
nix_builds = [".#demo"]
publish_attic = true
attic_app = ".#push-flake-inputs"
system_runners = { x86_64-linux = "ubuntu-24.04" }

[release.artifacts]
substituters = ["https://cache.example"]
trusted_public_keys = ["cache.example:abc"]

[release.attic]
cache = "demo"
url = "https://attic.example"
token_name = "demo"
token_secret = "ATTIC_TOKEN"
"#;
    let temp = init_package(true);
    let config = temp.path().join("simit.toml");
    let workflows = temp.path().join(".github/workflows");
    let generate = |args: &[&str]| {
        let output = simit()
            .current_dir(temp.path())
            .args(["init", "ci"])
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    fs::write(&config, CONFIG).unwrap();
    generate(&[]);
    generate(&["--check", "--diff"]);

    let direct = "cachix/install-nix-action@13d8dd58da0234aa297dedd986986ccb8e7f3e24 # v31.11.1";
    let composite = format!("caniko/simit/.github/actions/nix-setup@{SHA}");
    let cases = [
        ("ci.yaml", &["test", "gate-generated-parity"][..], 2),
        ("nix-builds.yaml", &["build"][..], 1),
        ("prebuild.yaml", &["build"][..], 1),
    ];
    let before = cases.map(|(file, jobs, count)| {
        let yaml = read(&workflows.join(file));
        let parsed: serde_yaml::Value = serde_yaml::from_str(&yaml).unwrap();
        assert_eq!(parsed["permissions"]["contents"].as_str(), Some("read"));
        for job in jobs {
            assert!(parsed["jobs"][*job].is_mapping(), "{file}: missing {job}");
        }
        assert_eq!(yaml.matches(direct).count(), count, "{file}");
        assert!(!yaml.contains(&composite));
        yaml
    });
    let custody = read(&workflows.join("producer-custody.yaml"));
    assert!(before[0].contains("Configure GitHub input transport"));
    assert!(before[1].contains("github.event.pull_request.head.sha"));
    assert!(before[1].contains("Prepare Nix build evidence"));
    assert!(before[2].contains("github.event.repository.default_branch"));
    assert!(before[2].contains("secrets.ATTIC_TOKEN"));

    let persisted = read(&config);
    fs::write(
        &config,
        persisted.replacen(
            "[ci]",
            &format!("[ci]\nnix_setup_action_ref = \"{SHA}\""),
            1,
        ),
    )
    .unwrap();
    generate(&[]);
    generate(&["--check", "--diff"]);
    generate(&["--prebuild-only", "--check", "--diff"]);
    let audit = simit::registry::audit_ci(temp.path()).unwrap();
    assert_eq!(
        audit.status,
        simit::registry::FeatureStatus::Managed,
        "{audit:?}"
    );
    assert!(read(&config).contains(&format!("nix_setup_action_ref = \"{SHA}\"")));
    assert_eq!(read(&workflows.join("producer-custody.yaml")), custody);
    for ((file, _, _), yaml) in cases.into_iter().zip(before) {
        let opted_in = read(&workflows.join(file));
        assert_yaml_parses(&opted_in);
        // Full byte comparison covers triggers, check names, checkout refs,
        // permissions, transport, evidence uploads and push-only publication.
        assert_eq!(opted_in, yaml.replace(direct, &composite), "{file}");
    }
}

#[test]
fn nix_setup_action_rejects_unpinned_and_non_lowercase_refs() {
    let temp = init_package(true);
    for invalid in [
        "trunk",
        "v1",
        "",
        "0123456789abcdef0123456789abcdef0123456",
        "0123456789abcdef0123456789Abcdef01234567",
        "0123456789abcdef0123456789gbcdef01234567",
        "0123456789abcdef0123456789abcdef012345678",
    ] {
        let config = format!("[ci]\nnix_setup_action_ref = \"{invalid}\"\n");
        fs::write(temp.path().join("simit.toml"), config).unwrap();
        let output = simit()
            .current_dir(temp.path())
            .args(["init", "ci"])
            .output()
            .unwrap();
        assert!(!output.status.success(), "{invalid:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains(
                "[ci].nix_setup_action_ref must be a 40-character lowercase Git revision"
            ),
            "{stderr}"
        );
        assert!(!temp.path().join(".github").exists());
    }
}

#[test]
fn github_prebuild_is_reusable_publishes_attic_and_tracks_drift() {
    let temp = init_flake_only();
    fs::write(
        temp.path().join("simit.toml"),
        r#"[prebuild]
release_archives = true
publish_attic = true
attic_app = ".#push-flake-inputs"

[prebuild.system_runners]
"aarch64-linux" = "ubuntu-24.04-arm"
"x86_64-linux" = "ubuntu-24.04"

[ci]
provider = "actions"
platform = "github"
runtime = "nix"
nix_builds = [".#server", ".#worker"]

[release.artifacts]
prebuild_binaries = true
substituters = ["https://cache.example"]
trusted_public_keys = ["cache.example:abc"]

[release.attic]
cache = "demo"
url = "https://attic.example"
token_name = "demo"
token_secret = "ATTIC_TOKEN"
"#,
    )
    .unwrap();
    fs::create_dir_all(temp.path().join(".github/workflows")).unwrap();
    fs::write(
        temp.path().join(".github/workflows/nix-builds.yaml"),
        format!(
            "{}\nname: obsolete\n",
            simit::render::ci::GENERATED_WORKFLOW_MARKER
        ),
    )
    .unwrap();

    let status = simit()
        .current_dir(temp.path())
        .args(["init", "ci", "--platform", "github", "--runtime", "nix"])
        .status()
        .unwrap();
    assert!(status.success());
    assert!(
        !temp
            .path()
            .join(".github/workflows/nix-builds.yaml")
            .exists()
    );

    let workflow = read(&temp.path().join(".github/workflows/prebuild.yaml"));
    assert_yaml_parses(&workflow);
    let yaml: serde_yaml::Value = serde_yaml::from_str(&workflow).unwrap();
    // A push and its PR must each retain their required prebuild check.
    assert_eq!(
        yaml["concurrency"]["group"].as_str(),
        Some(
            "${{ github.workflow_ref }}-${{ github.event_name }}-${{ github.event.pull_request.head.repo.full_name || github.repository }}-${{ github.head_ref || github.ref_name }}-prebuild"
        )
    );
    assert_eq!(
        yaml["concurrency"]["cancel-in-progress"].as_str(),
        Some(
            "${{ !inputs.release && (github.event_name == 'push' || github.event_name == 'pull_request') }}"
        )
    );
    assert!(workflow.contains("workflow_call:\n    inputs:\n      release:"));
    assert!(workflow.contains("secrets:\n      attic_token:\n        required: true"));
    assert!(workflow.contains("runs-on: ${{ matrix.runner }}"));
    assert!(workflow.contains("timeout-minutes: 180"));
    assert!(workflow.contains("--print-build-logs --max-jobs 1 --cores 2"));
    assert!(workflow.contains("nix build '.#server' --out-link '.simit-prebuild/ci-0'"));
    assert!(
        workflow.contains("nix build '.#release-bundle' --out-link '.simit-prebuild/release-0'")
    );
    assert!(workflow.contains("nix run '.#push-flake-inputs'"));
    assert!(workflow.contains("HARBOR_ATTIC_MANIFEST: attic-paths.txt"));
    // Ephemeral hosted runner: also publish build-time outputs (crane deps).
    assert!(workflow.contains("HARBOR_ATTIC_BUILT_PATHS: \"1\""));
    assert!(workflow.contains("github.event.repository.default_branch"));
    assert!(workflow.contains("name: flake-inputs-${{ matrix.system }}"));
    assert!(!workflow.contains("attic push"));
    assert!(!workflow.contains("default-server"));
    assert!(!workflow.contains("attic login"));

    let audit = simit::registry::audit_ci(temp.path()).unwrap();
    assert_eq!(audit.status, simit::registry::FeatureStatus::Managed);
    fs::write(
        temp.path().join(".github/workflows/prebuild.yaml"),
        format!("{workflow}\n# drift\n"),
    )
    .unwrap();
    assert_eq!(
        simit::registry::audit_ci(temp.path()).unwrap().status,
        simit::registry::FeatureStatus::Drift
    );
}

#[test]
fn github_prebuild_is_additive_to_forgejo_crow_ci() {
    let temp = init_package(true);
    fs::write(
        temp.path().join("simit.toml"),
        r#"[prebuild]
publish_attic = true
attic_app = ".#push-flake-inputs"

[prebuild.system_runners]
"x86_64-linux" = "ubuntu-24.04"

[ci]
provider = "crow"
platform = "forgejo"
runtime = "nix"
runner = "atlas-nix-trusted"

[release.attic]
cache = "demo"
url = "https://attic.example"
token_name = "demo"
token_secret = "ATTIC_TOKEN"
"#,
    )
    .unwrap();

    let status = simit()
        .current_dir(temp.path())
        .args(["init", "ci"])
        .status()
        .unwrap();
    assert!(status.success());
    assert!(temp.path().join(".crow/build.yaml").is_file());

    let prebuild = read(&temp.path().join(".github/workflows/prebuild.yaml"));
    assert_yaml_parses(&prebuild);
    assert!(prebuild.contains("runs-on: ${{ matrix.runner }}"));
    assert!(prebuild.contains("nix run '.#push-flake-inputs'"));
    assert_eq!(
        simit::registry::audit_ci(temp.path()).unwrap().status,
        simit::registry::FeatureStatus::Managed
    );
}

#[test]
#[cfg(unix)]
fn github_prebuild_attic_publication_retries_transient_failures() {
    use std::os::unix::fs::PermissionsExt;

    let temp = init_flake_only();
    fs::write(
        temp.path().join("simit.toml"),
        r#"[prebuild]
publish_attic = true
attic_app = ".#push-flake-inputs"

[prebuild.system_runners]
"x86_64-linux" = "ubuntu-24.04"

[ci]
provider = "actions"
platform = "github"
runtime = "nix"
nix_builds = [".#server"]

[release.attic]
cache = "demo"
url = "https://attic.example"
token_name = "demo"
token_secret = "ATTIC_TOKEN"
"#,
    )
    .unwrap();
    let status = simit()
        .current_dir(temp.path())
        .args(["init", "ci", "--platform", "github", "--runtime", "nix"])
        .status()
        .unwrap();
    assert!(status.success());
    let workflow: serde_yaml::Value =
        serde_yaml::from_str(&read(&temp.path().join(".github/workflows/prebuild.yaml"))).unwrap();
    let script = workflow["jobs"]["build"]["steps"]
        .as_sequence()
        .unwrap()
        .iter()
        .find(|step| step["name"].as_str() == Some("Publish flake inputs to Attic"))
        .unwrap()["run"]
        .as_str()
        .unwrap()
        .to_owned();

    // Stub `nix` fails until its call count reaches `SUCCEED_ON`; `sleep` is stubbed out.
    let bin = temp.path().join("stub-bin");
    fs::create_dir_all(&bin).unwrap();
    for (name, body) in [
        (
            "nix",
            "#!/bin/sh\necho \"$@\" >> \"$CALLS\"\n[ \"$(wc -l < \"$CALLS\")\" -ge \"$SUCCEED_ON\" ]\n",
        ),
        ("sleep", "#!/bin/sh\n"),
    ] {
        let path = bin.join(name);
        fs::write(&path, body).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    }
    for (succeed_on, success, calls) in [(2, true, 2), (9, false, 3)] {
        let log = temp.path().join(format!("calls-{succeed_on}"));
        let status = Command::new("bash")
            .args(["-e", "-c", &script])
            .env(
                "PATH",
                format!("{}:{}", bin.display(), std::env::var("PATH").unwrap()),
            )
            .env("CALLS", &log)
            .env("SUCCEED_ON", succeed_on.to_string())
            .status()
            .unwrap();
        assert_eq!(status.success(), success, "{script}");
        assert_eq!(read(&log), "run .#push-flake-inputs\n".repeat(calls));
    }
}

#[test]
fn crow_prebuild_publishes_attic_on_default_branch_pushes() {
    let config = r#"[prebuild]
provider = "crow"
publish_attic = true
attic_app = ".#push-flake-inputs"
nix_builds = [".#packages.x86_64-linux.server"]

[ci]
provider = "actions"
platform = "github"
runtime = "nix"

[ci.crow]
nix_image = "nixos/nix:2.34.8"
labels = { group = "infra", platform = "linux/amd64" }
skip_clone = true

[release.attic]
cache = "demo"
url = "https://attic.example"
token_name = "demo"
token_secret = "DEMO_ATTIC_TOKEN"
"#;
    let temp = init_flake_only();
    fs::write(temp.path().join("simit.toml"), config).unwrap();
    let prebuild_only = |check: bool| {
        let mut args = vec!["init", "ci", "--prebuild-only"];
        if check {
            args.push("--check");
        }
        simit()
            .current_dir(temp.path())
            .args(args)
            .status()
            .unwrap()
            .success()
    };
    assert!(prebuild_only(false));
    assert!(!temp.path().join(".github/workflows/prebuild.yaml").exists());

    let workflow = read(&temp.path().join(".crow/prebuild.yaml"));
    let yaml: serde_yaml::Value = serde_yaml::from_str(&workflow).unwrap();
    // Publication is pinned to pushes of the default branch; PRs never see the secret.
    assert_eq!(yaml["when"].as_sequence().unwrap().len(), 1);
    assert_eq!(yaml["when"][0]["event"].as_str(), Some("push"));
    assert_eq!(
        yaml["when"][0]["branch"].as_str(),
        Some("${CI_REPO_DEFAULT_BRANCH}")
    );
    assert_eq!(yaml["labels"]["group"].as_str(), Some("infra"));
    // The prebuild builds the checked-out flake, so it keeps the clone.
    assert!(yaml.get("skip_clone").is_none());
    let step = &yaml["steps"][0];
    assert_eq!(step["image"].as_str(), Some("nixos/nix:2.34.8"));
    // The push app reads ATTIC_TOKEN whatever the Crow secret is named.
    assert_eq!(
        step["environment"]["ATTIC_TOKEN"]["from_secret"].as_str(),
        Some("DEMO_ATTIC_TOKEN")
    );
    let commands = step["commands"]
        .as_sequence()
        .unwrap()
        .iter()
        .map(|command| command.as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(
        commands,
        [
            "mkdir -p .simit-prebuild",
            "nix build '.#packages.x86_64-linux.server' --out-link '.simit-prebuild/ci-0' --print-build-logs",
            "test -n \"$${ATTIC_TOKEN:-}\"",
            "nix run '.#push-flake-inputs'",
        ]
    );
    assert!(prebuild_only(true));

    // The full GitHub-primary scope keeps the Crow prebuild, and the registry expects it.
    assert!(
        simit()
            .current_dir(temp.path())
            .args(["init", "ci", "--runner", "ubuntu-24.04"])
            .status()
            .unwrap()
            .success()
    );
    assert_eq!(read(&temp.path().join(".crow/prebuild.yaml")), workflow);
    assert_eq!(
        simit::registry::audit_ci(temp.path()).unwrap().status,
        simit::registry::FeatureStatus::Managed
    );

    // GitHub runner labels and branch filters have no Crow meaning.
    let runners = "\n[prebuild.system_runners]\n\"x86_64-linux\" = \"ubuntu-24.04\"\n";
    fs::write(temp.path().join("simit.toml"), format!("{config}{runners}")).unwrap();
    assert!(!prebuild_only(true));

    // Moving back to the GitHub prebuild retires the Crow pipeline and its secret use.
    let github = config.replace("provider = \"crow\"\n", "");
    fs::write(temp.path().join("simit.toml"), format!("{github}{runners}")).unwrap();
    assert!(!prebuild_only(true));
    assert!(prebuild_only(false));
    assert!(!temp.path().join(".crow/prebuild.yaml").exists());
    assert!(
        temp.path()
            .join(".github/workflows/prebuild.yaml")
            .is_file()
    );
}

#[test]
#[cfg(unix)]
fn crow_qualification_separates_evaluation_from_frozen_realization() {
    use std::os::unix::fs::PermissionsExt;

    let temp = init_flake_only();
    let config = r#"[prebuild]
provider = "crow"
qualify = [".#checks.x86_64-linux.server^dev,out"]
nix_builds = [".#packages.x86_64-linux.tool"]
qualify_max_jobs = 1
qualify_cores = 2
qualify_timeout_minutes = 90
qualify_capture_results = true
qualify_split_evaluation = true

[ci]
provider = "actions"
platform = "github"
runtime = "nix"
"#;
    fs::write(temp.path().join("simit.toml"), config).unwrap();
    let generate = || {
        simit()
            .current_dir(temp.path())
            .args(["init", "ci", "--prebuild-only"])
            .output()
            .unwrap()
    };
    let generated = generate();
    assert!(generated.status.success(), "{generated:?}");
    let file = fs::read_dir(temp.path().join(".crow"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| {
            path.file_name()
                .unwrap()
                .to_string_lossy()
                .contains("server")
        })
        .unwrap();
    let workflow: serde_yaml::Value = serde_yaml::from_str(&read(&file)).unwrap();
    let raw = workflow["steps"][0]["commands"][0].as_str().unwrap();
    // Crow blanks any unescaped `${...}`; only `$${...}` survives substitution.
    assert!(!raw.replace("$${", "").contains("${"), "{raw}");
    let script = raw.replace("$${", "${");
    assert!(script.contains("--dry-run --json"));
    assert!(script.contains("--stdin"));
    assert!(script.contains("plan.json"));
    assert!(script.contains("gcroots/per-user"));
    let bin = temp.path().join("bin");
    fs::create_dir(&bin).unwrap();
    for (name, content) in [
        (
            "git",
            "#!/bin/sh\ncase \"$1\" in rev-parse) printf '%040d\\n' 1;; grep) exit 1;; esac\n",
        ),
        (
            "nix",
            r#"#!/bin/sh
printf '%s\n' "$*" >> nix-calls
if [ "$1" = flake ]; then printf '{}\n'; exit; fi
case " $* " in
  *' --dry-run '*)
    test "${FAIL_PLAN:-0}" = 0 || exit 42
    printf '[{"drvPath":"/nix/store/00000000000000000000000000000000-fixture.drv","outputs":{"dev":"/nix/store/fixture-dev","out":"/nix/store/fixture"}}]\n' ;;
  *' eval '*) printf '/nix/store/00000000000000000000000000000000-fixture.drv^dev,out\n' ;;
  *' --stdin '*)
    cat > realized-targets
    printf '[{"drvPath":"/nix/store/00000000000000000000000000000000-fixture.drv","outputs":{"dev":"/nix/store/fixture-dev","out":"/nix/store/fixture"}}]\n'
    exit 7 ;;
  *) exit 99 ;;
esac
"#,
        ),
    ] {
        fs::write(bin.join(name), content).unwrap();
        fs::set_permissions(bin.join(name), fs::Permissions::from_mode(0o755)).unwrap();
    }
    fs::write(temp.path().join("flake.lock"), "{}\n").unwrap();
    let path = std::env::join_paths(
        std::iter::once(bin).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let run = |fail_plan: &str| {
        Command::new("sh")
            .current_dir(temp.path())
            .env("PATH", &path)
            .env("NIX_STATE_DIR", temp.path().join("nix-state"))
            .env("FAIL_PLAN", fail_plan)
            .args(["-c", &script])
            .output()
            .unwrap()
    };
    let output = run("0");
    assert_eq!(output.status.code(), Some(7), "{output:?}");
    assert_eq!(
        read(&temp.path().join("realized-targets")),
        "/nix/store/00000000000000000000000000000000-fixture.drv^dev,out\n"
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains("\"exit_status\":7"));
    assert!(stdout.contains("fixture-dev"));
    let calls = read(&temp.path().join("nix-calls"));
    let realize = calls.lines().find(|line| line.contains("--stdin")).unwrap();
    assert!(!realize.contains(".#"));
    assert!(realize.contains("--max-jobs 1 --cores 2"));
    let users = temp.path().join("nix-state/gcroots/per-user");
    let user = fs::read_dir(users).unwrap().next().unwrap().unwrap().path();
    let roots = fs::read_dir(user).unwrap().next().unwrap().unwrap().path();
    let indirect = fs::read_link(roots.join("1")).unwrap();
    assert!(indirect.starts_with(temp.path()));
    assert_eq!(
        fs::read_link(indirect).unwrap(),
        Path::new("/nix/store/00000000000000000000000000000000-fixture.drv")
    );
    fs::remove_file(temp.path().join("realized-targets")).unwrap();
    let failure = run("1");
    assert_eq!(failure.status.code(), Some(42), "{failure:?}");
    assert!(!temp.path().join("realized-targets").exists());
    assert!(!String::from_utf8_lossy(&failure.stdout).contains("fixture-dev"));
    fs::write(
        temp.path().join("simit.toml"),
        config.replace(
            "qualify_capture_results = true",
            "qualify_capture_results = false",
        ),
    )
    .unwrap();
    assert!(!generate().status.success());
}

#[test]
fn crow_prebuild_qualify_runs_secret_free_on_pull_requests() {
    let config = r#"[prebuild]
provider = "crow"
publish_attic = true
attic_app = ".#push-flake-inputs"
nix_builds = [".#packages.x86_64-linux.server"]
qualify = [".#checks.x86_64-linux.clippy"]

[ci]
provider = "actions"
platform = "github"
runtime = "nix"

[ci.crow]
nix_image = "nixos/nix:2.34.8"
labels = { group = "infra", platform = "linux/amd64" }

[release.attic]
cache = "demo"
url = "https://attic.example"
token_name = "demo"
token_secret = "ATTIC_TOKEN"
"#;
    let temp = init_flake_only();
    fs::write(temp.path().join("simit.toml"), config).unwrap();
    let prebuild_only = |check: bool| {
        let mut args = vec!["init", "ci", "--prebuild-only"];
        if check {
            args.push("--check");
        }
        simit()
            .current_dir(temp.path())
            .args(args)
            .status()
            .unwrap()
            .success()
    };
    assert!(prebuild_only(false));
    assert!(temp.path().join(".crow/prebuild.yaml").is_file());

    // One workflow per command, so each gets the repository timeout.
    let qualify = |job: &str| {
        temp.path()
            .join(format!(".crow/prebuild-qualify-{job}.yaml"))
    };
    let expected = [
        (
            "flake-check",
            "nix flake check --no-build --no-update-lock-file",
        ),
        (
            "clippy",
            "nix build '.#checks.x86_64-linux.clippy' --no-link --print-build-logs --no-update-lock-file",
        ),
        (
            "server",
            "nix build '.#packages.x86_64-linux.server' --no-link --print-build-logs --no-update-lock-file",
        ),
    ];
    for (job, command) in expected {
        let workflow = read(&qualify(job));
        let yaml: serde_yaml::Value = serde_yaml::from_str(&workflow).unwrap();
        assert_eq!(
            yaml["name"].as_str(),
            Some(format!("qualify-{job}").as_str())
        );
        assert_eq!(yaml["when"][0]["event"].as_str(), Some("pull_request"));
        assert_eq!(yaml["when"][1]["event"].as_str(), Some("push"));
        assert_eq!(
            yaml["when"][1]["branch"].as_str(),
            Some("${CI_REPO_DEFAULT_BRANCH}")
        );
        assert_eq!(yaml["labels"]["group"].as_str(), Some("infra"));
        // Pull requests run these workflows, so they never receive a secret.
        assert!(!workflow.contains("from_secret"));
        assert_eq!(yaml["steps"].as_sequence().unwrap().len(), 1);
        assert_eq!(yaml["steps"][0]["commands"][0].as_str(), Some(command));
        assert_eq!(yaml["steps"][0]["commands"].as_sequence().unwrap().len(), 1);
    }
    let workflow = read(&qualify("clippy"));
    assert!(prebuild_only(true));

    // The full GitHub-primary scope keeps the workflows, and the registry expects them.
    assert!(
        simit()
            .current_dir(temp.path())
            .args(["init", "ci", "--runner", "ubuntu-24.04"])
            .status()
            .unwrap()
            .success()
    );
    assert_eq!(read(&qualify("clippy")), workflow);
    assert_eq!(
        simit::registry::audit_ci(temp.path()).unwrap().status,
        simit::registry::FeatureStatus::Managed
    );

    // Dropping qualify retires the generated workflows in both scopes, and
    // the earlier single-file pipeline as well.
    let without = config.replace("qualify = [\".#checks.x86_64-linux.clippy\"]\n", "");
    fs::write(temp.path().join("simit.toml"), &without).unwrap();
    assert!(!prebuild_only(true));
    assert!(
        simit()
            .current_dir(temp.path())
            .args(["init", "ci", "--runner", "ubuntu-24.04"])
            .status()
            .unwrap()
            .success()
    );
    assert!(!qualify("clippy").exists());
    fs::write(qualify("clippy"), &workflow).unwrap();
    fs::write(temp.path().join(".crow/qualify.yaml"), &workflow).unwrap();
    assert!(prebuild_only(false));
    assert!(!qualify("clippy").exists());
    assert!(!temp.path().join(".crow/qualify.yaml").exists());

    // The GitHub prebuild qualifies PRs itself, so qualify is Crow-only.
    let github = config.replace("provider = \"crow\"\n", "")
        + "\n[prebuild.system_runners]\n\"x86_64-linux\" = \"ubuntu-24.04\"\n";
    fs::write(temp.path().join("simit.toml"), github).unwrap();
    assert!(!prebuild_only(false));
}

#[test]
#[cfg(unix)]
fn crow_qualification_bounds_work_and_retains_failed_result_receipts() {
    use std::os::unix::fs::PermissionsExt;

    let config = r#"[prebuild]
provider = "crow"
nix_builds = [".#packages.x86_64-linux.server"]
qualify = [".#checks.x86_64-linux.clippy"]
qualify_serial = true
qualify_max_jobs = 1
qualify_cores = 2
qualify_timeout_minutes = 90
qualify_capture_results = true

[ci]
provider = "actions"
platform = "github"
runtime = "nix"
"#;
    let temp = init_flake_only();
    fs::write(temp.path().join("simit.toml"), config).unwrap();
    let generate = || {
        simit()
            .current_dir(temp.path())
            .args(["init", "ci", "--prebuild-only"])
            .output()
            .unwrap()
    };
    let output = generate();
    assert!(output.status.success(), "{output:?}");
    let mut previous = None;
    let mut build_script = String::new();
    for job in ["flake-check", "clippy", "server"] {
        let workflow = read(
            &temp
                .path()
                .join(format!(".crow/prebuild-qualify-{job}.yaml")),
        );
        let yaml: serde_yaml::Value = serde_yaml::from_str(&workflow).unwrap();
        assert!(!workflow.contains("from_secret"));
        assert_eq!(yaml["when"][0]["event"], "pull_request");
        if let Some(previous) = previous {
            assert_eq!(yaml["depends_on"][0], previous);
        } else {
            assert!(yaml["depends_on"].is_null());
        }
        previous = Some(format!("qualify-{job}"));
        let script = yaml["steps"][0]["commands"][0].as_str().unwrap();
        assert!(script.contains("--no-update-lock-file"));
        assert!(script.contains("--max-jobs 1 --cores 2"));
        assert!(script.contains("timeout --signal=TERM --kill-after=30s 90m"));
        assert!(script.contains("simit.crow-qualification.v1"));
        if job == "server" {
            assert!(script.contains("--json"));
            assert!(!script.replace("$${", "").contains("${"), "{script}");
            build_script = script.replace("$${", "${");
        }
    }
    // Execute the generated command with disposable executables, not real Nix.
    // A failing realization must preserve both its JSON output and exit status.
    let cgroup = temp.path().join("cgroup");
    let memory = cgroup.join("step");
    fs::create_dir_all(&memory).unwrap();
    fs::write(cgroup.join("memory.events"), "oom_kill 99\n").unwrap();
    fs::write(memory.join("memory.events"), "oom_kill 0\n").unwrap();
    fs::write(memory.join("memory.max"), "7516192768\n").unwrap();
    fs::write(memory.join("memory.peak"), "4096\n").unwrap();
    let membership = temp.path().join("membership");
    fs::write(&membership, "0::/step\n").unwrap();
    build_script = build_script
        .replace("/sys/fs/cgroup", cgroup.to_str().unwrap())
        .replace("/proc/self/cgroup", membership.to_str().unwrap());
    let bin = temp.path().join("bin");
    fs::create_dir(&bin).unwrap();
    for (name, script) in [
        (
            "git",
            r#"#!/bin/sh
case "$1" in
  rev-parse) printf '%040d\n' 1 ;;
  grep) test "${FIXTURE_LFS:-0}" = 1 ;;
  lfs) touch lfs-ready ;;
  status)
    if [ "${FIXTURE_STATUS_FAIL:-0}" = 1 ]; then exit 42; fi
    if [ "${FIXTURE_DIRTY:-0}" = 1 ] || { [ "${FIXTURE_LFS:-0}" = 1 ] && [ ! -f lfs-ready ]; }; then
      printf ' M design/fixture.fig\n'
    fi ;;
esac
"#,
        ),
        (
            "nix",
            r#"#!/bin/sh
printf '%s\n' "$*" >> nix-calls
case " $* " in
  *' nixpkgs#git-lfs '*) printf '%s\n' "$FIXTURE_LFS_PATH" ;;
  *) if [ "$1" = flake ]; then
       printf '{"locked":{"rev":"fixture"}}\n'
     else
       printf '[{"drvPath":"/nix/store/fixture.drv","outputs":{"out":"/nix/store/fixture"}}]\n'
       printf 'oom_kill 1\n' > "$FIXTURE_MEMORY_DIR/memory.events"
       printf '8192\n' > "$FIXTURE_MEMORY_DIR/memory.peak"
       exit 7
     fi ;;
esac
"#,
        ),
    ] {
        fs::write(bin.join(name), script).unwrap();
        fs::set_permissions(bin.join(name), fs::Permissions::from_mode(0o755)).unwrap();
    }
    fs::write(temp.path().join("flake.lock"), "{}\n").unwrap();
    let path = std::env::join_paths(
        std::iter::once(bin).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let lfs_path = temp.path().join("lfs-tool");
    fs::create_dir_all(lfs_path.join("bin")).unwrap();
    let run = |variables: &[(&str, &str)]| {
        Command::new("sh")
            .current_dir(temp.path())
            .env("PATH", &path)
            .env("FIXTURE_LFS_PATH", &lfs_path)
            .env("FIXTURE_MEMORY_DIR", &memory)
            .envs(variables.iter().copied())
            .args(["-c", &build_script])
            .output()
            .unwrap()
    };
    let output = run(&[]);
    assert_eq!(output.status.code(), Some(7), "{output:?}");
    let stdout = String::from_utf8(output.stdout).unwrap();
    let receipt_line = stdout
        .lines()
        .find(|line| line.starts_with("{\"schema\""))
        .unwrap();
    let receipt: serde_json::Value = serde_json::from_str(receipt_line).unwrap();
    assert_eq!(receipt["source_commit"], format!("{:040}", 1));
    assert_eq!(receipt["installable"], ".#packages.x86_64-linux.server");
    assert_eq!(receipt["exit_status"], 7);
    assert!(stdout.contains("/nix/store/fixture.drv"));
    assert!(stdout.contains("\"rev\":\"fixture\""));
    let evidence = fs::read_dir(temp.path().join(".simit-qualification"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let before = read(&evidence.join("memory-before.txt"));
    let after = read(&evidence.join("memory-after.txt"));
    assert!(before.contains("scope=membership"));
    assert!(before.contains("memory.events:\noom_kill 0"));
    assert!(before.contains("memory.max:\n7516192768"));
    assert!(after.contains("memory.events:\noom_kill 1"));
    assert!(after.contains("memory.peak:\n8192"));
    assert!(stdout.contains(&before) && stdout.contains(&after));
    // The baseline is printed before the build, so a hard kill still shows it.
    assert!(stdout.find(&before).unwrap() < stdout.find(receipt_line).unwrap());
    assert!(!stdout.contains("oom_kill 99"));
    assert!(stdout.contains("unavailable"));

    let lfs = run(&[("FIXTURE_LFS", "1")]);
    assert_eq!(lfs.status.code(), Some(7), "{lfs:?}");
    assert!(temp.path().join("lfs-ready").exists());
    let calls = read(&temp.path().join("nix-calls"));
    let bootstrap = calls
        .lines()
        .find(|line| line.contains("nixpkgs#git-lfs"))
        .unwrap();
    assert!(bootstrap.contains("--inputs-from ."));
    assert!(bootstrap.contains("--no-update-lock-file"));
    assert!(bootstrap.contains("--max-jobs 1 --cores 2"));

    let dirty = run(&[("FIXTURE_DIRTY", "1")]);
    assert_eq!(dirty.status.code(), Some(1), "{dirty:?}");
    assert!(String::from_utf8_lossy(&dirty.stderr).contains("design/fixture.fig"));
    assert!(!String::from_utf8_lossy(&dirty.stdout).contains("/nix/store/fixture.drv"));
    fs::write(&membership, "0::/missing\n").unwrap();
    let unreadable = run(&[("FIXTURE_STATUS_FAIL", "1")]);
    assert_eq!(unreadable.status.code(), Some(42), "{unreadable:?}");
    assert!(String::from_utf8_lossy(&unreadable.stdout).contains("scope=mount-root-fallback"));

    for invalid in [
        config.replace("qualify_cores = 2", "qualify_cores = 0"),
        config.replace("qualify_max_jobs = 1", "qualify_max_jobs = 0"),
        config.replace(
            "qualify_timeout_minutes = 90",
            "qualify_timeout_minutes = 0",
        ),
        config.replace(
            "qualify = [\".#checks.x86_64-linux.clippy\"]",
            "qualify = []",
        ),
    ] {
        fs::write(temp.path().join("simit.toml"), invalid).unwrap();
        assert!(!generate().status.success());
    }
}

#[test]
fn crow_prebuild_rejects_unqualified_crow_ci_nix_builds() {
    let temp = init_package(true);
    let config = r#"[prebuild]
provider = "crow"
publish_attic = true
attic_app = ".#push-flake-inputs"
nix_builds = [".#server"]

[release.attic]
cache = "demo"
url = "https://attic.example"
token_name = "demo"
token_secret = "ATTIC_TOKEN"
"#;
    let crow_ci = |config: &str| {
        fs::write(temp.path().join("simit.toml"), config).unwrap();
        simit()
            .current_dir(temp.path())
            .args([
                "init",
                "ci",
                "--ci-provider",
                "crow",
                "--platform",
                "forgejo",
                "--runtime",
                "nix",
                "--runner",
                "crow-agent",
            ])
            .output()
            .unwrap()
    };
    assert!(crow_ci(config).status.success());
    assert!(temp.path().join(".crow/prebuild.yaml").is_file());

    // A CLI-selected Crow primary never builds [ci].nix_builds on PRs either.
    let output = crow_ci(&format!("{config}\n[ci]\nnix_builds = [\".#checks\"]\n"));
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("does not qualify [ci].nix_builds"));
}

#[test]
fn crow_python_ci_keeps_the_crow_prebuild() {
    let temp = init_python_project();
    let config = fs::read_to_string(temp.path().join("simit.toml")).unwrap_or_default();
    fs::write(
        temp.path().join("simit.toml"),
        format!(
            "{config}\n[ci.crow]\npaths_include = ['**/*.py']\npaths_exclude = ['docs/**']\n\n[prebuild]\nprovider = \"crow\"\npublish_attic = true\nattic_app = \".#push-flake-inputs\"\nnix_builds = [\".#default\"]\n\n[release.attic]\ncache = \"demo\"\nurl = \"https://attic.example\"\ntoken_name = \"demo\"\ntoken_secret = \"ATTIC_TOKEN\"\n"
        ),
    )
    .unwrap();
    let output = simit()
        .current_dir(temp.path())
        .args([
            "init",
            "ci",
            "--platform",
            "forgejo",
            "--ci-provider",
            "crow",
            "--runtime",
            "nix",
            "--runner",
            "atlas-nix-trusted",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_crow_push_only_maintained_branches(&temp.path().join(".crow/ci.yaml"));
    let ci: serde_yaml::Value =
        serde_yaml::from_str(&read(&temp.path().join(".crow/ci.yaml"))).unwrap();
    for trigger in ci["when"].as_sequence().unwrap() {
        assert_eq!(trigger["path"]["include"][0], "**/*.py");
        assert_eq!(trigger["path"]["exclude"][0], "docs/**");
    }
    assert!(temp.path().join(".crow/prebuild.yaml").is_file());
}

#[test]
fn crow_python_ci_rejects_crow_check_command() {
    let temp = init_python_project();
    let config = fs::read_to_string(temp.path().join("simit.toml")).unwrap_or_default();
    fs::write(
        temp.path().join("simit.toml"),
        format!("{config}\n[ci.crow]\ncheck_command = \"make check\"\n"),
    )
    .unwrap();
    let output = simit()
        .current_dir(temp.path())
        .args([
            "init",
            "ci",
            "--platform",
            "forgejo",
            "--ci-provider",
            "crow",
            "--runtime",
            "nix",
            "--runner",
            "atlas-nix-trusted",
        ])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("Python uv Crow CI path"));
}

#[test]
fn crow_ci_rejects_non_forgejo_platforms() {
    let temp = init_package(true);

    let status = simit()
        .current_dir(temp.path())
        .args([
            "init",
            "ci",
            "--ci-provider",
            "crow",
            "--platform",
            "github",
            "--runner",
            "crow-agent",
        ])
        .status()
        .unwrap();
    assert!(!status.success());
    assert!(!temp.path().join(".crow/build.yaml").exists());
    assert!(!temp.path().join(".github/workflows/ci.yaml").exists());

    let status = simit()
        .current_dir(temp.path())
        .args([
            "init",
            "ci",
            "--ci-provider",
            "crow",
            "--platform",
            "gitlab",
            "--runner",
            "crow-agent",
        ])
        .status()
        .unwrap();
    assert!(!status.success());
}

#[test]
fn crow_ci_accepts_default_forgejo_platform() {
    let temp = init_package(true);

    let status = simit()
        .current_dir(temp.path())
        .args([
            "init",
            "ci",
            "--ci-provider",
            "crow",
            "--runner",
            "crow-agent",
        ])
        .status()
        .unwrap();
    assert!(status.success());
    assert_crow_push_only_maintained_branches(&temp.path().join(".crow/build.yaml"));
}

// Branch pushes besides the default branch and updater refs duplicate PR runs.
fn assert_crow_push_only_maintained_branches(path: &Path) {
    let yaml: serde_yaml::Value = serde_yaml::from_str(&read(path)).unwrap();
    let when = yaml["when"].as_sequence().unwrap();
    assert_eq!(when.len(), 2);
    assert_eq!(when[0]["event"].as_str(), Some("push"));
    assert_eq!(
        when[0]["branch"],
        serde_yaml::from_str::<serde_yaml::Value>(
            r#"["${CI_REPO_DEFAULT_BRANCH}", "simit/update/**"]"#
        )
        .unwrap()
    );
    assert_eq!(when[1]["event"].as_str(), Some("pull_request"));
    assert!(when[1]["branch"].is_null());
}

#[test]
fn crow_jsonnet_audit_gate_is_inferred_on_regeneration() {
    let temp = init_package(true);
    let root = temp.path();
    let ci = "[ci]\nprovider = 'crow'\nplatform = 'forgejo'\nrunner = 'codefloe-global'\nruntime = 'cargo'\n";
    let crow = "[ci.crow]\nformat = 'jsonnet'\n";
    fs::write(
        root.join("simit.toml"),
        format!("{ci}with_audit = true\n{crow}"),
    )
    .unwrap();
    let output = simit()
        .current_dir(root)
        .args(["init", "ci"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let workflow = fs::read_to_string(root.join(".crow/build.jsonnet")).unwrap();
    assert!(workflow.contains("\"name\": \"cargo-audit\""), "{workflow}");
    fs::write(root.join("simit.toml"), format!("{ci}{crow}")).unwrap();
    let check = simit()
        .current_dir(root)
        .args(["init", "ci", "--check"])
        .output()
        .unwrap();
    assert!(
        check.status.success(),
        "{}",
        String::from_utf8_lossy(&check.stderr)
    );
}

#[test]
#[cfg(unix)]
fn crow_audit_provisions_database_in_its_own_step() {
    use std::os::unix::fs::PermissionsExt;

    for runtime in ["cargo", "nix"] {
        let temp = init_package(true);
        let root = temp.path();
        fs::write(root.join("simit.toml"), format!("[ci]\nprovider = 'crow'\nplatform = 'forgejo'\nrunner = 'codefloe-global'\nruntime = '{runtime}'\nwith_audit = true\n")).unwrap();
        let output = simit()
            .current_dir(root)
            .args(["init", "ci"])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        // Regeneration without the explicit setting must still infer the audit gate.
        fs::write(root.join("simit.toml"), format!("[ci]\nprovider = 'crow'\nplatform = 'forgejo'\nrunner = 'codefloe-global'\nruntime = '{runtime}'\n")).unwrap();
        let check = simit()
            .current_dir(root)
            .args(["init", "ci", "--check"])
            .output()
            .unwrap();
        assert!(
            check.status.success(),
            "{}",
            String::from_utf8_lossy(&check.stderr)
        );
        let workflow = fs::read_to_string(root.join(".crow/build.yaml")).unwrap();
        let yaml: serde_yaml::Value = serde_yaml::from_str(&workflow).unwrap();
        let audit = yaml["steps"]
            .as_sequence()
            .unwrap()
            .iter()
            .find(|step| step["name"] == "cargo-audit")
            .unwrap();
        let commands = audit["commands"].as_sequence().unwrap();
        let pinned = runtime == "cargo";
        assert_eq!(commands.len(), 1 + usize::from(pinned));
        if pinned {
            assert!(commands[0].as_str().unwrap().contains("$$(rustup default)"));
        }
        let raw_command = commands.last().unwrap().as_str().unwrap();
        assert!(!raw_command.replace("$$", "").contains('$'));
        let command = raw_command.replace("$$", "$");
        assert!(!command.contains("cargo audit "));
        if runtime == "nix" {
            assert!(
                command.contains(
                    "nix develop -c cargo metadata --format-version=1 --locked >/dev/null"
                ),
                "{command}"
            );
            assert!(
                command.contains("nix develop -c cargo metadata --format-version=1 >/dev/null"),
                "{command}"
            );
        }

        let bin = root.join("bin");
        fs::create_dir(&bin).unwrap();
        let nix_bin = root.join("nix-bin");
        fs::create_dir(&nix_bin).unwrap();
        for (name, script) in [
            (
                "cargo",
                "#!/bin/sh\n[ -z \"$FAIL_LOCK\" ] || exit 40\nif [ -f Cargo.lock ]; then [ \"$*\" = 'metadata --format-version=1 --locked' ] || exit 50; else [ \"$*\" = 'metadata --format-version=1' ] || exit 50; fi\n",
            ),
            (
                "git",
                "#!/bin/sh\n[ -z \"$FAIL_CLONE\" ] || exit 41\n[ \"$1 $2 $3 $4 $5 $6 $7 $8\" = '-c http.lowSpeedLimit=1024 -c http.lowSpeedTime=30 clone --depth 1 https://github.com/RustSec/advisory-db.git' ] || exit 42\nmkdir -p \"$9\"\ntouch \"$9/fixture\"\n",
            ),
            (
                "curl",
                "#!/bin/sh\n[ -z \"$FAIL_DOWNLOAD\" ] || exit 46\nwhile [ \"$#\" -gt 2 ] && [ \"$1\" != -o ]; do shift; done\n[ \"$1\" = -o ] && touch \"$2\" || exit 47\n",
            ),
            (
                "sha256sum",
                "#!/bin/sh\n[ \"$*\" = '-c -' ] && [ -z \"$FAIL_CHECKSUM\" ] || exit 48\ncat >/dev/null\n",
            ),
            (
                "tar",
                "#!/bin/sh\n[ \"$1\" = -xOzf ] && [ \"$3\" = -- ] && [ \"$4\" = cargo-audit-x86_64-unknown-linux-musl-v0.23.0/cargo-audit ] && [ \"$#\" = 4 ] || exit 49\ncat \"$FIXTURE_AUDIT\"\n",
            ),
            (
                "uname",
                "#!/bin/sh\ncase \"$1\" in -s) echo Linux;; -m) echo x86_64;; *) exit 1;; esac\n",
            ),
            (
                "nix",
                "#!/bin/sh\ncase \"$1\" in\n  develop) [ \"$2\" = -c ] && [ \"$3\" = cargo ] || exit 45; shift 2 ;;\n  shell) [ \"$1 $2 $3 $4 $5 $6 $7\" = 'shell --extra-experimental-features nix-command flakes nixpkgs#git nixpkgs#cargo-audit nixpkgs#cargo -c' ] && [ \"$8\" != cargo ] || exit 45; shift 7 ;;\n  *) exit 45 ;;\nesac\nPATH=\"$NIX_BIN:$PATH\"\nexport PATH\nexec \"$@\"\n",
            ),
        ] {
            let path = if matches!(name, "git" | "cargo") && runtime == "nix" {
                nix_bin.join(name)
            } else {
                bin.join(name)
            };
            fs::write(&path, script).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let audit_tool = nix_bin.join("cargo-audit");
        fs::write(&audit_tool, "#!/bin/sh\nif [ \"$*\" = --version ]; then echo 'cargo-audit 0.23.0'; exit 0; fi\n[ \"$1\" = audit ] && [ \"$2\" = --db ] && [ -f \"$3/fixture\" ] && [ \"$4\" = --no-fetch ] && [ \"$#\" = 4 ] || exit 43\n[ -z \"$FAIL_AUDIT\" ] || exit 44\n").unwrap();
        fs::set_permissions(&audit_tool, fs::Permissions::from_mode(0o755)).unwrap();
        for (failure, expected, cargo_home, existing) in [
            ("", 0, false, false),
            ("", 0, true, true),
            ("FAIL_LOCK", 40, false, true),
            ("FAIL_CLONE", 41, false, true),
            ("FAIL_AUDIT", 44, false, true),
            ("FAIL_DOWNLOAD", 46, false, true),
            ("FAIL_CHECKSUM", 48, false, true),
        ] {
            if runtime == "nix" && (failure == "FAIL_DOWNLOAD" || failure == "FAIL_CHECKSUM") {
                continue;
            }
            let home = root.join(format!("home-{failure}-{cargo_home}"));
            fs::create_dir(&home).unwrap();
            let cargo = if cargo_home {
                home.join("custom cargo")
            } else {
                home.join(".cargo")
            };
            if existing {
                fs::create_dir_all(cargo.join("advisory-db")).unwrap();
                fs::write(cargo.join("advisory-db/keep"), "keep").unwrap();
            }
            let scratch = home.join("tmp");
            fs::create_dir(&scratch).unwrap();
            let inherited_path = std::env::var_os("PATH").unwrap();
            let paths: Vec<_> = std::env::split_paths(&inherited_path).collect();
            let coreutils = paths.iter().find(|p| p.join("mktemp").is_file()).unwrap();
            let shell = paths.iter().find(|p| p.join("sh").is_file()).unwrap();
            let path = std::env::join_paths([bin.as_path(), coreutils.as_path(), shell.as_path()])
                .unwrap();
            let mut run = Command::new(shell.join("sh"));
            run.arg("-c")
                .arg(&command)
                .current_dir(root)
                .env("HOME", &home)
                .env("TMPDIR", &scratch)
                .env("FIXTURE_AUDIT", &audit_tool)
                .env("NIX_BIN", &nix_bin)
                .env_remove("CARGO_HOME")
                .env("PATH", path);
            if !failure.is_empty() {
                run.env(failure, "1");
            }
            if cargo_home {
                run.env("CARGO_HOME", home.join("custom cargo"));
            }
            let output = run.output().unwrap();
            assert_eq!(
                output.status.code(),
                Some(expected),
                "{runtime} {failure}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            if existing {
                assert_eq!(
                    fs::read_to_string(cargo.join("advisory-db/keep")).unwrap(),
                    "keep"
                );
            }
            assert_eq!(fs::read_dir(scratch).unwrap().count(), 0);
            assert!(fs::read_dir(root).unwrap().all(|entry| {
                !entry
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".simit-cargo-tools.")
            }));
        }
    }
}

#[test]
fn crow_prebuilt_cargo_tools_run_in_their_own_gate_containers() {
    for runtime in ["cargo", "nix"] {
        let temp = init_package(true);
        let root = temp.path();
        fs::write(root.join("simit.toml"), format!("[ci]\nprovider = 'crow'\nplatform = 'forgejo'\nrunner = 'codefloe-global'\nruntime = '{runtime}'\nwith_audit = true\nwith_deny = true\nwith_nextest = true\n")).unwrap();
        let output = simit()
            .env("HOME", root)
            .env("XDG_CONFIG_HOME", root.join("config"))
            .current_dir(root)
            .args(["init", "ci"])
            .output()
            .unwrap();
        assert!(output.status.success(), "{runtime}: {output:?}");
        let content = read(&root.join(".crow/build.yaml"));
        assert!(!content.contains("cargo install"));
        let yaml: serde_yaml::Value = serde_yaml::from_str(&content).unwrap();
        let steps = yaml["steps"].as_sequence().unwrap();
        let command = |name: &str| {
            let step = steps.iter().find(|step| step["name"] == name).unwrap();
            let commands = step["commands"].as_sequence().unwrap();
            let pinned = runtime == "cargo"
                && matches!(name, "cargo-audit" | "cargo-deny" | "cargo-nextest");
            assert_eq!(commands.len(), 1 + usize::from(pinned), "{name}");
            if pinned {
                assert!(commands[0].as_str().unwrap().contains("$$(rustup default)"));
            }
            commands.last().unwrap().as_str().unwrap()
        };
        let nextest_check = steps.iter().any(|step| step["name"] == "nextest-tool");
        if runtime == "nix" {
            assert!(nextest_check);
            assert!(!content.contains("simit-cargo-tools."));
            assert_eq!(
                command("nextest-tool"),
                "nix develop -c cargo-nextest --version"
            );
            assert_eq!(
                command("cargo-nextest"),
                "nix develop -c cargo nextest run --all-features"
            );
            assert_eq!(
                command("cargo-deny"),
                "nix develop -c cargo deny check bans licenses sources"
            );
            continue;
        }
        assert!(!nextest_check);
        for (tool, gate) in [
            ("cargo-audit", "cargo-audit audit --db"),
            ("cargo-deny", "cargo-deny deny check"),
            ("cargo-nextest", "cargo-nextest nextest run"),
        ] {
            let raw = command(tool);
            assert!(!raw.replace("$$", "").contains('$'), "{raw}");
            let script = raw.replace("$$", "$");
            assert!(script.contains("mktemp -d \"$PWD/.simit-cargo-tools."));
            assert!(script.contains("trap 'rm -rf -- \"$bin\"' EXIT"));
            assert!(!script.contains("GITHUB_PATH"));
            let mut remaining = script.as_str();
            for marker in [
                "sha256sum -c -",
                "tar -xOzf",
                &format!("test \"$(command -v {tool})\""),
                &format!("PATH=\"$bin\" {tool} --version"),
                gate,
            ] {
                remaining = remaining
                    .split_once(marker)
                    .unwrap_or_else(|| panic!("missing or out of order: {marker}\n{script}"))
                    .1;
            }
        }
    }
}

#[test]
fn crow_ci_can_delegate_project_checks_to_a_single_command() {
    let temp = init_package(true);
    fs::write(
        temp.path().join("simit.toml"),
        r#"[ci]
provider = "crow"
platform = "forgejo"
runner = "codefloe-global"
runtime = "nix"

[ci.crow]
check_command = "nix develop -c cargo run --locked -p demo-ci -- ci"
"#,
    )
    .unwrap();

    let status = simit()
        .current_dir(temp.path())
        .args(["init", "ci"])
        .status()
        .unwrap();
    assert!(status.success());
    let workflow = fs::read_to_string(temp.path().join(".crow/build.yaml")).unwrap();
    let yaml: serde_yaml::Value = serde_yaml::from_str(&workflow).unwrap();
    let steps = yaml["steps"].as_sequence().unwrap();
    assert!(steps.iter().any(|step| {
        step["name"] == "project-check"
            && step["commands"][0] == "nix develop -c cargo run --locked -p demo-ci -- ci"
    }));
    assert!(!workflow.contains("cargo test"));
    assert!(!workflow.contains("cargo package"));
    assert!(
        simit()
            .current_dir(temp.path())
            .args(["init", "ci", "--check"])
            .status()
            .unwrap()
            .success()
    );
}

#[test]
fn crow_check_push_secret_never_reaches_pull_requests() {
    let temp = init_package(true);
    fs::write(
        temp.path().join("simit.toml"),
        r#"[ci]
provider = "crow"
platform = "forgejo"
runtime = "nix"

[ci.crow]
check_command = "nix develop -c cargo run -p demo-ci -- ci"
check_push_secret = "ATTIC_TOKEN"
"#,
    )
    .unwrap();
    assert!(
        simit()
            .current_dir(temp.path())
            .args(["init", "ci"])
            .status()
            .unwrap()
            .success()
    );
    let workflow = fs::read_to_string(temp.path().join(".crow/build.yaml")).unwrap();
    let yaml: serde_yaml::Value = serde_yaml::from_str(&workflow).unwrap();
    let steps = yaml["steps"].as_sequence().unwrap();
    assert_eq!(
        steps.len(),
        3,
        "Nix setup and both event-specific full gates"
    );
    let push = steps
        .iter()
        .find(|step| step["name"] == "project-check-push")
        .unwrap();
    let pr = steps
        .iter()
        .find(|step| step["name"] == "project-check-pr")
        .unwrap();
    assert_eq!(
        push["commands"], pr["commands"],
        "no quality gate may be dropped on PRs"
    );
    assert_eq!(
        push["environment"]["ATTIC_TOKEN"]["from_secret"],
        "ATTIC_TOKEN"
    );
    assert_eq!(push["when"][0]["event"], "push");
    assert_eq!(pr["when"][0]["event"], "pull_request");
    assert!(pr["environment"].get("ATTIC_TOKEN").is_none());
    assert!(steps[0]["environment"].get("ATTIC_TOKEN").is_none());
    assert!(
        simit()
            .current_dir(temp.path())
            .args(["init", "ci", "--check"])
            .status()
            .unwrap()
            .success()
    );
}

#[test]
fn crow_check_secret_reaches_every_event_in_one_gate() {
    let temp = init_package(true);
    let config = temp.path().join("simit.toml");
    fs::write(
        &config,
        r#"[ci]
provider = "crow"
platform = "forgejo"
runtime = "nix"

[ci.crow]
check_command = "nix develop -c cargo run -p demo-ci -- ci"
check_secret = "ATTIC_TOKEN"
"#,
    )
    .unwrap();
    assert!(
        simit()
            .current_dir(temp.path())
            .args(["init", "ci"])
            .status()
            .unwrap()
            .success()
    );
    let workflow = fs::read_to_string(temp.path().join(".crow/build.yaml")).unwrap();
    let yaml: serde_yaml::Value = serde_yaml::from_str(&workflow).unwrap();
    let steps = yaml["steps"].as_sequence().unwrap();
    assert_eq!(steps.len(), 2, "Nix setup and one event-agnostic gate");
    let gate = &steps[1];
    assert_eq!(gate["name"], "project-check");
    assert_eq!(
        gate["environment"]["ATTIC_TOKEN"]["from_secret"],
        "ATTIC_TOKEN"
    );
    assert!(gate.get("when").is_none(), "the gate runs on every event");
    assert!(steps[0]["environment"].get("ATTIC_TOKEN").is_none());

    let mut both = fs::read_to_string(&config).unwrap();
    both.push_str("check_push_secret = \"ATTIC_TOKEN\"\n");
    fs::write(&config, both).unwrap();
    let output = simit()
        .current_dir(temp.path())
        .args(["init", "ci", "--check"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("mutually exclusive"));
}

#[test]
fn crow_check_push_secret_requires_a_gate_and_cannot_also_be_global() {
    let temp = init_package(true);
    let config = temp.path().join("simit.toml");
    fs::write(
        &config,
        "[ci]\nprovider = \"crow\"\n[ci.crow]\ncheck_push_secret = \"ATTIC_TOKEN\"\n",
    )
    .unwrap();
    let output = simit()
        .current_dir(temp.path())
        .args(["init", "ci", "--check"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("requires check_command"));

    fs::write(&config, "[ci]\nprovider = \"crow\"\nrequired_secrets = [\"ATTIC_TOKEN\"]\n[ci.crow]\ncheck_command = \"cargo test\"\ncheck_push_secret = \"ATTIC_TOKEN\"\n").unwrap();
    let output = simit()
        .current_dir(temp.path())
        .args(["init", "ci", "--check"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("must not also be a global required_secret")
    );
}

#[test]
fn infer_project_ci_target_prefers_config_over_marked_workflows() {
    let temp = init_package(true);
    fs::write(
        temp.path().join("simit.toml"),
        "[ci]\nplatform = \"github\"\n",
    )
    .unwrap();
    fs::create_dir_all(temp.path().join(".crow")).unwrap();

    let target = simit::registry::infer_project_ci_target(temp.path()).unwrap();
    assert_eq!(
        target,
        Some(simit::ci_resolution::CiBackend::Actions {
            platform: simit::cli::Platform::Github
        })
    );
}

#[test]
fn infer_project_ci_target_falls_back_to_marked_workflows() {
    let temp = init_package(true);
    fs::create_dir_all(temp.path().join(".crow")).unwrap();
    fs::write(
        temp.path().join(".crow/build.yaml"),
        format!(
            "{}\nname: build\n",
            simit::render::ci::GENERATED_WORKFLOW_MARKER
        ),
    )
    .unwrap();

    let target = simit::registry::infer_project_ci_target(temp.path()).unwrap();
    assert_eq!(target, Some(simit::ci_resolution::CiBackend::Crow));
}

#[test]
fn infer_project_ci_target_returns_none_for_unmarked_workspace() {
    let temp = init_package(true);
    fs::create_dir_all(temp.path().join(".github/workflows")).unwrap();
    fs::write(temp.path().join(".github/workflows/ci.yaml"), "name: ci\n").unwrap();

    assert_eq!(
        simit::registry::infer_project_ci_target(temp.path()).unwrap(),
        None
    );
}

#[test]
fn github_nix_only_keeps_single_runner_when_no_system_map_is_configured() {
    let temp = init_flake_only();

    let status = simit()
        .current_dir(temp.path())
        .args([
            "init",
            "ci",
            "--platform",
            "github",
            "--runtime",
            "nix",
            "--runner",
            "ubuntu-24.04",
        ])
        .status()
        .unwrap();
    assert!(status.success());

    let workflow = read(&temp.path().join(".github/workflows/ci.yaml"));
    assert_yaml_parses(&workflow);
    assert!(workflow.contains("runs-on: ubuntu-24.04"));
    assert!(workflow.contains("run: nix flake check\n"));
    assert!(!workflow.contains("matrix:"));
}

#[test]
fn github_nix_only_can_select_flake_evaluation_without_building_checks() {
    let temp = init_flake_only();
    fs::write(
        temp.path().join("simit.toml"),
        r#"[ci]
platform = "github"
runtime = "nix"
runner = "ubuntu-24.04"
components = ["flake-evaluation"]
"#,
    )
    .unwrap();

    let status = simit()
        .current_dir(temp.path())
        .args(["init", "ci", "--platform", "github", "--runtime", "nix"])
        .status()
        .unwrap();
    assert!(status.success());

    let workflow = read(&temp.path().join(".github/workflows/ci.yaml"));
    assert_yaml_parses(&workflow);
    assert!(workflow.contains("run: nix flake check --no-build\n"));
    assert!(!workflow.contains("run: nix flake check\n"));
    assert!(!workflow.contains("Build flake checks"));
}

#[test]
fn github_nix_only_rejects_invalid_native_runner_maps() {
    let temp = init_flake_only();
    fs::write(
        temp.path().join("simit.toml"),
        r#"[ci]
platform = "github"
runtime = "nix"
runner = "ubuntu-24.04"

[ci.nix_system_runners]
"aarch64-linux" = ""
"#,
    )
    .unwrap();

    let output = simit()
        .current_dir(temp.path())
        .args(["init", "ci", "--platform", "github", "--runtime", "nix"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("[ci].runner cannot be combined with [ci].nix_system_runners"));
}

#[test]
fn generic_rust_ci_does_not_generate_publish_workflow_by_default() {
    let temp = init_package(true);

    let status = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args(["init", "ci", "--platform", "forgejo"])
        .status()
        .unwrap();
    assert!(status.success());

    let ci = read(&temp.path().join(".forgejo/workflows/ci.yaml"));
    assert_yaml_parses(&ci);
    assert!(temp.path().join(".forgejo/workflows/ci.yaml").exists());
    assert!(
        !temp
            .path()
            .join(".forgejo/workflows/publish-crate.yaml")
            .exists()
    );
    assert!(!temp.path().join("keys/maintainers.gpg").exists());
}

#[test]
fn package_metadata_nix_builds_validate_and_render() {
    let temp = init_package(true);
    let manifest = temp.path().join("Cargo.toml");
    let base = read(&manifest);
    fs::write(
        &manifest,
        format!(
            "{base}\n[package.metadata.simit.ci]\nplatform = \"github\"\nprovider = \"actions\"\nruntime = \"nix\"\nnix_builds = [\"\"]\n"
        ),
    )
    .unwrap();
    let invalid = simit()
        .current_dir(temp.path())
        .args(["init", "ci", "--platform", "github"])
        .output()
        .unwrap();
    assert!(!invalid.status.success());
    assert!(String::from_utf8_lossy(&invalid.stderr).contains("[ci].nix_builds"));

    fs::write(
        &manifest,
        format!(
            "{base}\n[package.metadata.simit.ci]\nplatform = \"github\"\nprovider = \"actions\"\nruntime = \"nix\"\nnix_builds = [\".#oci-api\", \".#oci-etl\"]\nextra_setup = [\"echo prepare-runner\"]\n"
        ),
    )
    .unwrap();
    let status = simit()
        .current_dir(temp.path())
        .args(["init", "ci", "--platform", "github"])
        .status()
        .unwrap();
    assert!(status.success());

    let workflow = read(&temp.path().join(".github/workflows/nix-builds.yaml"));
    assert_yaml_parses(&workflow);
    assert!(workflow.contains("permissions:\n  contents: read"));
    assert!(
        workflow
            .contains("group: ${{ github.workflow_ref }}-${{ github.event_name }}-${{ github.head_ref || github.ref_name }}")
    );
    assert!(workflow.contains("- \".#oci-api\""));
    assert!(workflow.contains("- \".#oci-etl\""));
    assert!(workflow.contains("run: echo prepare-runner"));
    assert!(workflow.contains("runs-on: ubuntu-latest"));
    assert!(workflow.contains("fail-fast: false"));
    assert!(workflow.contains("max-parallel: 2"));
    assert!(workflow.contains("run: nix build --no-link \"$INSTALLABLE\""));
    assert!(!workflow.contains("secrets."));
}

#[test]
fn generic_flake_integrated_rust_ci_auto_selects_nix_without_publish() {
    let temp = init_package(true);
    fs::write(
        temp.path().join("flake.nix"),
        r#"{
  outputs = { self }: {
    packages.x86_64-linux.default = {};
    apps.x86_64-linux.default = { type = "app"; program = "/bin/demo"; };
    checks.x86_64-linux.demo = {};
    devShells.x86_64-linux.default = {};
    nixosModules.default = {};
    homeModules.default = {};
    lib = {};
  };
}
"#,
    )
    .unwrap();

    let status = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args([
            "init",
            "ci",
            "--platform",
            "forgejo",
            "--with-audit",
            "--with-deny",
            "--with-docs",
        ])
        .status()
        .unwrap();
    assert!(status.success());

    let ci = read(&temp.path().join(".forgejo/workflows/ci.yaml"));
    assert_yaml_parses(&ci);
    assert!(ci.contains("NIX_CONFIG: \"experimental-features = nix-command flakes\""));
    assert!(ci.contains("run: nix flake check"));
    assert!(ci.contains("nix develop -c cargo test"));
    assert!(ci.contains("nix develop"));
    assert!(ci.contains("cargo doc"));
    assert!(ci.contains("--no-deps --all-features"));
    assert!(
        !temp
            .path()
            .join(".forgejo/workflows/publish-crate.yaml")
            .exists()
    );
    assert!(!temp.path().join("keys/maintainers.gpg").exists());

    let simit_toml = read(&temp.path().join("simit.toml"));
    assert!(simit_toml.contains("runtime = \"nix\""));
    assert!(simit_toml.contains("with_audit = true"));
    assert!(simit_toml.contains("with_deny = true"));
    assert!(simit_toml.contains("with_docs = true"));
    assert!(!simit_toml.contains("publish_crates = true"));
}

#[test]
fn forgejo_nix_can_generate_codeberg_pages_workflow() {
    let temp = init_package(true);

    let status = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args([
            "init",
            "ci",
            "--platform",
            "forgejo",
            "--runtime",
            "nix",
            "--with-codeberg-pages",
            "--pages-repo",
            "caniko/plinth",
            "--pages-canonical-domain",
            "plinth.tartanoglu.com",
        ])
        .status()
        .unwrap();
    assert!(status.success());

    let pages = read(&temp.path().join(".forgejo/workflows/pages.yaml"));
    assert_yaml_parses(&pages);
    assert!(pages.contains("# Generated by simit."));
    assert!(pages.contains("name: pages"));
    assert!(pages.contains("      - trunk"));
    assert!(pages.contains("group: ${{ codeberg.workflow }}-${{ codeberg.ref }}"));
    assert!(pages.contains("runs-on: atlas"));
    assert!(pages.contains("      - name: Validate Pages domain"));
    assert!(pages.contains("nix build .#site --out-link result-pages-site"));
    assert!(!pages.contains("--no-link"));
    assert!(pages.contains("grep -qx plinth.tartanoglu.com result-pages-site/.domains"));
    assert!(pages.contains("CODEBERG_TOKEN: ${{ secrets.codeberg_token }}"));
    assert!(pages.contains("test -n \"$CODEBERG_TOKEN\""));
    assert!(pages.contains("git config user.name \"forgejo-actions\""));
    assert!(pages.contains(
        "git remote add pages-origin \"https://caniko:${CODEBERG_TOKEN}@codeberg.org/caniko/plinth.git\""
    ));
    assert!(pages.contains("DEPLOY_REMOTE=pages-origin nix run .#deploy-pages"));

    let simit_toml = read(&temp.path().join("simit.toml"));
    assert!(simit_toml.contains("[ci.pages]"));
    assert!(simit_toml.contains("repo = \"caniko/plinth\""));
    assert!(simit_toml.contains("canonical_domain = \"plinth.tartanoglu.com\""));

    let check = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args(["init", "ci", "--platform", "forgejo", "--check"])
        .status()
        .unwrap();
    assert!(check.success());
}

#[test]
fn github_nix_can_generate_github_pages_workflow() {
    let temp = init_package(true);
    fs::write(
        temp.path().join("simit.toml"),
        "[ci]\nextra_setup = [\"echo prepare-pages-cache\"]\n",
    )
    .unwrap();

    let status = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args([
            "init",
            "ci",
            "--platform",
            "github",
            "--runtime",
            "nix",
            "--runner",
            "ubuntu-latest",
            "--with-codeberg-pages",
            "--pages-repo",
            "caniko/plinth",
            "--pages-canonical-domain",
            "plinth.tartanoglu.com",
            "--pages-site-output",
            ".#public-site",
            "--pages-source-branch",
            "docs",
        ])
        .status()
        .unwrap();
    assert!(status.success());

    let pages = read(&temp.path().join(".github/workflows/pages.yaml"));
    assert_yaml_parses(&pages);
    let value: serde_yaml::Value = serde_yaml::from_str(&pages).unwrap();
    assert_eq!(value["concurrency"]["group"], "github-pages");
    assert_eq!(value["concurrency"]["cancel-in-progress"], false);
    assert!(value["on"]["workflow_dispatch"].is_null());
    assert_eq!(value["on"]["push"]["branches"][0], "docs");
    let ci: serde_yaml::Value =
        serde_yaml::from_str(&read(&temp.path().join(".github/workflows/ci.yaml"))).unwrap();
    assert_ne!(ci["concurrency"]["group"], value["concurrency"]["group"]);
    assert_eq!(ci["concurrency"]["cancel-in-progress"], true);
    let permissions = value["permissions"].as_mapping().unwrap();
    assert_eq!(permissions.len(), 1);
    assert_eq!(value["permissions"]["contents"], "read");
    let jobs = value["jobs"].as_mapping().unwrap();
    assert_eq!(jobs.len(), 2);
    let build = &value["jobs"]["build"];
    let deploy = &value["jobs"]["deploy"];
    assert_eq!(build["runs-on"], "ubuntu-latest");
    assert_eq!(deploy["runs-on"], "ubuntu-latest");
    assert_eq!(deploy["needs"], "build");
    assert_eq!(deploy["permissions"].as_mapping().unwrap().len(), 2);
    assert_eq!(deploy["permissions"]["pages"], "write");
    assert_eq!(deploy["permissions"]["id-token"], "write");
    assert_eq!(deploy["environment"]["name"], "github-pages");
    assert_eq!(
        deploy["environment"]["url"],
        "${{ steps.deployment.outputs.page_url }}"
    );
    let artifact = "github-pages-${{ github.run_attempt }}";
    assert_eq!(build["outputs"]["artifact_name"], artifact);
    let steps = build["steps"].as_sequence().unwrap();
    assert!(
        steps[0]["uses"]
            .as_str()
            .unwrap()
            .starts_with("actions/checkout@")
    );
    let upload = steps.last().unwrap();
    assert!(
        upload["uses"]
            .as_str()
            .unwrap()
            .starts_with("actions/upload-pages-artifact@")
    );
    assert_eq!(upload["with"]["name"], artifact);
    assert_eq!(upload["with"]["path"], "result-pages-site");
    let steps = deploy["steps"].as_sequence().unwrap();
    assert_eq!(steps.len(), 2);
    assert!(
        steps[0]["uses"]
            .as_str()
            .unwrap()
            .starts_with("actions/configure-pages@")
    );
    assert!(
        steps[1]["uses"]
            .as_str()
            .unwrap()
            .starts_with("actions/deploy-pages@")
    );
    assert_eq!(steps[1]["id"], "deployment");
    assert_eq!(
        steps[1]["with"]["artifact_name"],
        "${{ needs.build.outputs.artifact_name }}"
    );
    assert!(pages.contains("nix build .#public-site --out-link result-pages-site"));
    assert!(!pages.contains("--no-link"));
    assert!(pages.contains("grep -qx plinth.tartanoglu.com result-pages-site/.domains"));
    assert!(!pages.contains("CODEBERG_TOKEN"));
    assert!(!pages.contains("codeberg.workflow"));
    let setup = pages.find("run: echo prepare-pages-cache").unwrap();
    assert!(pages.find("- name: Install Nix").unwrap() < setup);
    assert!(setup < pages.find("- name: Build Pages site").unwrap());
    let check = || {
        let output = simit_with_user_config(temp.path())
            .current_dir(temp.path())
            .args([
                "init",
                "ci",
                "--pages-only",
                "--platform",
                "github",
                "--check",
                "--diff",
            ])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    check();

    // Infer Pages fields from the two jobs even when the primary CI uses a
    // different runner and the project only declares shared setup.
    fs::write(
        temp.path().join("simit.toml"),
        "[ci]\nextra_setup = [\"echo prepare-pages-cache\"]\n",
    )
    .unwrap();
    for args in [
        &["init", "-q"][..],
        &[
            "remote",
            "add",
            "origin",
            "https://github.com/caniko/plinth",
        ],
    ] {
        let output = Command::new("git")
            .current_dir(temp.path())
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    }
    let ci_path = temp.path().join(".github/workflows/ci.yaml");
    fs::write(
        &ci_path,
        read(&ci_path).replace("runs-on: ubuntu-latest", "runs-on: ubuntu-24.04"),
    )
    .unwrap();
    check();

    // Passing `--pages-repo` explicitly must still preserve inferred branch/site fields.
    let override_check = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args([
            "init",
            "ci",
            "--pages-only",
            "--platform",
            "github",
            "--with-codeberg-pages",
            "--pages-repo",
            "caniko/plinth",
            "--check",
            "--diff",
        ])
        .output()
        .unwrap();
    assert!(
        override_check.status.success(),
        "{}",
        String::from_utf8_lossy(&override_check.stderr)
    );

    // Full CI regeneration without `[ci.pages]` must retain the managed GitHub
    // Pages workflow and preserve its runner rather than moving it to the primary CI runner.
    let assert_full_plan_pages = |expected_runs_on: &str| {
        let full_plan = simit_with_user_config(temp.path())
            .current_dir(temp.path())
            .args(["init", "ci", "--platform", "github", "--plan-json"])
            .output()
            .unwrap();
        assert!(
            full_plan.status.success(),
            "{}",
            String::from_utf8_lossy(&full_plan.stderr)
        );
        let plan: serde_json::Value = serde_json::from_slice(&full_plan.stdout).unwrap();
        let files = plan["files"].as_array().unwrap();
        let pages_entry = files
            .iter()
            .find(|file| file["relative_path"] == ".github/workflows/pages.yaml")
            .unwrap_or_else(|| panic!("expected pages.yaml in full CI plan: {plan}"));
        let pages_yaml: serde_yaml::Value =
            serde_yaml::from_str(pages_entry["content"].as_str().unwrap()).unwrap();
        let expected: serde_yaml::Value = serde_yaml::from_str(expected_runs_on).unwrap();
        assert_eq!(pages_yaml["jobs"]["build"]["runs-on"], expected);
        assert_eq!(pages_yaml["jobs"]["deploy"]["runs-on"], expected);
        let obsolete = plan["obsolete"].as_array().unwrap();
        assert!(
            !obsolete
                .iter()
                .any(|path| path == ".github/workflows/pages.yaml"),
            "pages.yaml must not be classified as obsolete: {plan}"
        );
    };
    assert_full_plan_pages("ubuntu-latest");

    // `--pages-only` and full regeneration must preserve multi-label runners such as `["self-hosted", "linux"]`.
    let pages_path = temp.path().join(".github/workflows/pages.yaml");
    fs::write(
        &pages_path,
        read(&pages_path).replace(
            "runs-on: ubuntu-latest",
            r#"runs-on: ["self-hosted", "linux"]"#,
        ),
    )
    .unwrap();
    let regen_multi_label = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args(["init", "ci", "--pages-only", "--platform", "github"])
        .output()
        .unwrap();
    assert!(
        regen_multi_label.status.success(),
        "{}",
        String::from_utf8_lossy(&regen_multi_label.stderr)
    );
    assert!(read(&pages_path).contains(r#"runs-on: ["self-hosted", "linux"]"#));
    check();
    assert_full_plan_pages(r#"["self-hosted", "linux"]"#);
}

#[test]
fn nix_only_github_full_plan_retains_inferred_pages_workflow() {
    let temp = TempDir::new().unwrap();
    fs::write(temp.path().join("flake.nix"), "{ outputs = _: {}; }\n").unwrap();
    for args in [
        &["init", "-q"][..],
        &[
            "remote",
            "add",
            "origin",
            "https://github.com/caniko/plinth",
        ],
    ] {
        let output = Command::new("git")
            .current_dir(temp.path())
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    }

    let status = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args([
            "init",
            "ci",
            "--pages-only",
            "--platform",
            "github",
            "--with-codeberg-pages",
            "--pages-repo",
            "caniko/plinth",
            "--pages-site-output",
            ".#public-site",
            "--pages-source-branch",
            "docs",
        ])
        .status()
        .unwrap();
    assert!(status.success());
    let _ = fs::remove_file(temp.path().join("simit.toml"));

    let pages_path = temp.path().join(".github/workflows/pages.yaml");
    fs::write(
        &pages_path,
        read(&pages_path).replace(
            "runs-on: ubuntu-latest",
            r#"runs-on: ["self-hosted", "linux"]"#,
        ),
    )
    .unwrap();

    let full_plan = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args(["init", "ci", "--platform", "github", "--plan-json"])
        .output()
        .unwrap();
    assert!(
        full_plan.status.success(),
        "{}",
        String::from_utf8_lossy(&full_plan.stderr)
    );
    let plan: serde_json::Value = serde_json::from_slice(&full_plan.stdout).unwrap();
    let files = plan["files"].as_array().unwrap();
    let pages_entry = files
        .iter()
        .find(|file| file["relative_path"] == ".github/workflows/pages.yaml")
        .unwrap_or_else(|| panic!("expected pages.yaml in Nix-only full CI plan: {plan}"));
    let pages_content = pages_entry["content"].as_str().unwrap();
    assert!(pages_content.contains("nix build .#public-site --out-link result-pages-site"));
    assert!(pages_content.contains(r#"runs-on: ["self-hosted", "linux"]"#));
    let obsolete = plan["obsolete"].as_array().unwrap();
    assert!(
        !obsolete
            .iter()
            .any(|path| path == ".github/workflows/pages.yaml"),
        "pages.yaml must not be classified as obsolete in Nix-only plan: {plan}"
    );

    // Generating the full Nix-only CI must pass `audit_ci` with no false drift
    // even when primary CI uses `ubuntu-latest` and Pages uses `["self-hosted", "linux"]`.
    let regen = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args(["init", "ci", "--platform", "github"])
        .output()
        .unwrap();
    assert!(
        regen.status.success(),
        "{}",
        String::from_utf8_lossy(&regen.stderr)
    );
    let _ = fs::remove_file(temp.path().join("simit.toml"));
    assert!(read(&pages_path).contains(r#"runs-on: ["self-hosted", "linux"]"#));
    assert!(
        read(&temp.path().join(".github/workflows/ci.yaml")).contains("runs-on: ubuntu-latest")
    );
    let audit = simit::registry::audit_ci(temp.path()).unwrap();
    assert_eq!(
        audit.status,
        simit::registry::FeatureStatus::Managed,
        "unexpected Nix-only audit status: {audit:?}"
    );

    // Drifting `ci.yaml` must suggest a repair command that omits `--runner`,
    // and following that repair command must preserve `pages.yaml`'s runner.
    let ci_path = temp.path().join(".github/workflows/ci.yaml");
    fs::write(&ci_path, format!("{}\n# drift\n", read(&ci_path))).unwrap();
    let check_drift = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args(["init", "ci", "--platform", "github", "--check"])
        .output()
        .unwrap();
    assert!(!check_drift.status.success());
    let stderr = String::from_utf8_lossy(&check_drift.stderr);
    assert!(
        stderr
            .contains("run `simit init ci --platform github --ci-provider actions --runtime nix`"),
        "unexpected Nix-only remediation: {stderr}"
    );
    assert!(
        !stderr.contains("--runner"),
        "remediation must not override inferred Pages runner: {stderr}"
    );
    let audit_json = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args(["projects", "audit", "--json", "."])
        .output()
        .unwrap();
    let audit_stdout = String::from_utf8_lossy(&audit_json.stdout);
    assert!(
        audit_stdout.contains("simit init ci --platform github --runtime nix")
            && !audit_stdout.contains("--runner"),
        "projects audit remediation must not inject --runner: {audit_stdout}"
    );
    let repair = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args([
            "init",
            "ci",
            "--platform",
            "github",
            "--ci-provider",
            "actions",
            "--runtime",
            "nix",
        ])
        .output()
        .unwrap();
    assert!(
        repair.status.success(),
        "{}",
        String::from_utf8_lossy(&repair.stderr)
    );
    assert!(read(&pages_path).contains(r#"runs-on: ["self-hosted", "linux"]"#));
    assert_eq!(
        simit::registry::audit_ci(temp.path()).unwrap().status,
        simit::registry::FeatureStatus::Managed
    );

    // A non-default scalar primary CI runner (`ubuntu-24.04`) with no `[ci].runner`
    // and distinct multi-label Pages runner must also audit clean, emit a repair
    // command without `--runner`, and preserve both runners when repaired.
    let regen_primary = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args([
            "init",
            "ci",
            "--platform",
            "github",
            "--runner",
            "ubuntu-24.04",
            "--primary-only",
        ])
        .output()
        .unwrap();
    assert!(
        regen_primary.status.success(),
        "{}",
        String::from_utf8_lossy(&regen_primary.stderr)
    );
    let _ = fs::remove_file(temp.path().join("simit.toml"));
    assert_eq!(
        simit::registry::audit_ci(temp.path()).unwrap().status,
        simit::registry::FeatureStatus::Managed
    );
    fs::write(&ci_path, format!("{}\n# drift\n", read(&ci_path))).unwrap();
    let audit_non_default = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args(["projects", "audit", "--json", "."])
        .output()
        .unwrap();
    let audit_non_default_stdout = String::from_utf8_lossy(&audit_non_default.stdout);
    assert!(
        audit_non_default_stdout.contains("simit init ci --platform github --runtime nix")
            && !audit_non_default_stdout.contains("--runner"),
        "projects audit remediation must preserve both runners: {audit_non_default_stdout}"
    );
    let repair_non_default = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args(["init", "ci", "--platform", "github", "--runtime", "nix"])
        .output()
        .unwrap();
    assert!(
        repair_non_default.status.success(),
        "{}",
        String::from_utf8_lossy(&repair_non_default.stderr)
    );
    let _ = fs::remove_file(temp.path().join("simit.toml"));
    assert!(read(&ci_path).contains("runs-on: ubuntu-24.04"));
    assert!(read(&pages_path).contains(r#"runs-on: ["self-hosted", "linux"]"#));
    assert_eq!(
        simit::registry::audit_ci(temp.path()).unwrap().status,
        simit::registry::FeatureStatus::Managed
    );

    // Replacing Pages `runs-on` with an expression must report drift consistently
    // in both `audit_ci` and `init ci --check`.
    fs::write(
        &pages_path,
        read(&pages_path).replace(
            r#"runs-on: ["self-hosted", "linux"]"#,
            "runs-on: ${{ vars.PAGES_RUNNER }}",
        ),
    )
    .unwrap();
    assert_eq!(
        simit::registry::audit_ci(temp.path()).unwrap().status,
        simit::registry::FeatureStatus::Drift
    );
    let check_expr = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args(["init", "ci", "--platform", "github", "--check"])
        .output()
        .unwrap();
    assert!(!check_expr.status.success());
}

#[test]
fn nix_only_forgejo_repair_preserves_distinct_pages_runner_with_persisted_config() {
    let temp = TempDir::new().unwrap();
    fs::write(temp.path().join("flake.nix"), "{ outputs = _: {}; }\n").unwrap();

    // Generate Forgejo Nix-only CI on `atlas` and Pages on `pages-runner`,
    // then drop `simit.toml` to simulate an existing unconfigured checkout.
    let init_primary = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args([
            "init",
            "ci",
            "--platform",
            "forgejo",
            "--runner",
            "atlas",
            "--primary-only",
        ])
        .output()
        .unwrap();
    assert!(
        init_primary.status.success(),
        "{}",
        String::from_utf8_lossy(&init_primary.stderr)
    );
    let init_pages = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args([
            "init",
            "ci",
            "--pages-only",
            "--platform",
            "forgejo",
            "--runner",
            "pages-runner",
            "--with-codeberg-pages",
            "--pages-repo",
            "caniko/plinth",
        ])
        .output()
        .unwrap();
    assert!(
        init_pages.status.success(),
        "{}",
        String::from_utf8_lossy(&init_pages.stderr)
    );
    let _ = fs::remove_file(temp.path().join("simit.toml"));

    let ci_path = temp.path().join(".forgejo/workflows/ci.yaml");
    let pages_path = temp.path().join(".forgejo/workflows/pages.yaml");
    assert!(read(&ci_path).contains("runs-on: atlas"));
    assert!(read(&pages_path).contains("runs-on: pages-runner"));
    assert_eq!(
        simit::registry::audit_ci(temp.path()).unwrap().status,
        simit::registry::FeatureStatus::Managed
    );

    // Introduce drift, run the first repair (which persists `simit.toml`), and
    // verify audit, `--check`, and a second repair all stay clean and keep both runners.
    fs::write(&ci_path, format!("{}\n# drift\n", read(&ci_path))).unwrap();
    let repair1 = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args(["init", "ci", "--platform", "forgejo", "--runtime", "nix"])
        .output()
        .unwrap();
    assert!(
        repair1.status.success(),
        "{}",
        String::from_utf8_lossy(&repair1.stderr)
    );
    assert!(temp.path().join("simit.toml").is_file());
    assert!(read(&ci_path).contains("runs-on: atlas"));
    assert!(read(&pages_path).contains("runs-on: pages-runner"));
    assert_eq!(
        simit::registry::audit_ci(temp.path()).unwrap().status,
        simit::registry::FeatureStatus::Managed
    );

    let check_after = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args([
            "init",
            "ci",
            "--platform",
            "forgejo",
            "--runtime",
            "nix",
            "--check",
        ])
        .output()
        .unwrap();
    assert!(
        check_after.status.success(),
        "{}",
        String::from_utf8_lossy(&check_after.stderr)
    );

    let repair2 = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args(["init", "ci", "--platform", "forgejo", "--runtime", "nix"])
        .output()
        .unwrap();
    assert!(
        repair2.status.success(),
        "{}",
        String::from_utf8_lossy(&repair2.stderr)
    );
    assert!(read(&ci_path).contains("runs-on: atlas"));
    assert!(read(&pages_path).contains("runs-on: pages-runner"));
    assert_eq!(
        simit::registry::audit_ci(temp.path()).unwrap().status,
        simit::registry::FeatureStatus::Managed
    );
}

#[test]
fn pages_only_preserves_primary_crow_ci() {
    let temp = init_package(true);
    fs::write(
        temp.path().join("simit.toml"),
        r#"[ci]
provider = "crow"
platform = "forgejo"
runtime = "nix"
runner = "atlas-nix-trusted"
"#,
    )
    .unwrap();
    fs::create_dir_all(temp.path().join(".crow")).unwrap();
    fs::write(
        temp.path().join(".crow/ci.yaml"),
        "existing crow workflow\n",
    )
    .unwrap();

    let status = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args([
            "init",
            "ci",
            "--pages-only",
            "--platform",
            "github",
            "--with-pages",
            "--pages-repo",
            "caniko/plinth",
            "--pages-canonical-domain",
            "plinth.tartanoglu.com",
        ])
        .status()
        .unwrap();
    assert!(status.success());

    let pages = read(&temp.path().join(".github/workflows/pages.yaml"));
    assert_yaml_parses(&pages);
    assert!(pages.contains("uses: actions/deploy-pages@"));
    assert_eq!(
        read(&temp.path().join(".crow/ci.yaml")),
        "existing crow workflow\n"
    );

    let simit_toml = read(&temp.path().join("simit.toml"));
    assert!(simit_toml.contains("provider = \"crow\""));
    assert!(simit_toml.contains("platform = \"forgejo\""));
    assert!(simit_toml.contains("[ci.pages]"));

    let check = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args([
            "init",
            "ci",
            "--pages-only",
            "--platform",
            "github",
            "--check",
        ])
        .status()
        .unwrap();
    assert!(check.success());
}

#[test]
fn pages_only_check_infers_managed_workflow_from_cargo_workspace() {
    let temp = init_package(true);
    let manifest = read(&temp.path().join("Cargo.toml"));
    fs::write(
        temp.path().join("Cargo.toml"),
        format!(
            "{manifest}\n[package.metadata.simit.ci]\nplatform = \"forgejo\"\nruntime = \"nix\"\n"
        ),
    )
    .unwrap();

    let status = simit()
        .current_dir(temp.path().join("src"))
        .args([
            "init",
            "ci",
            "--pages-only",
            "--platform",
            "forgejo",
            "--runner",
            "atlas",
            "--with-pages",
            "--pages-repo",
            "caniko/demo",
            "--pages-canonical-domain",
            "demo.example.com",
        ])
        .status()
        .unwrap();
    assert!(status.success());
    assert!(!temp.path().join("simit.toml").exists());

    let check = simit()
        .current_dir(temp.path().join("src"))
        .args([
            "init",
            "ci",
            "--pages-only",
            "--platform",
            "forgejo",
            "--check",
        ])
        .status()
        .unwrap();
    assert!(check.success());
}

#[test]
fn github_generation_drops_persisted_forgejo_runner() {
    let temp = init_package(true);
    fs::write(
        temp.path().join("simit.toml"),
        r#"[ci]
provider = "actions"
platform = "forgejo"
runtime = "nix"
runner = "codefloe-global"
"#,
    )
    .unwrap();

    let status = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args(["init", "ci", "--platform", "github"])
        .status()
        .unwrap();
    assert!(status.success());

    let ci = read(&temp.path().join(".github/workflows/ci.yaml"));
    assert!(ci.contains("runs-on: ubuntu-latest"));
    assert!(!ci.contains("codefloe-global"));
}

#[test]
fn persisted_codeberg_pages_overrides_survive_regeneration() {
    let temp = init_package(true);

    let status = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args([
            "init",
            "ci",
            "--platform",
            "forgejo",
            "--runtime",
            "nix",
            "--with-codeberg-pages",
            "--pages-repo",
            "caniko/rs-harbor",
            "--pages-canonical-domain",
            "rs-harbor.tartanoglu.com",
            "--pages-site-output",
            "./site#site",
            "--pages-deploy-app",
            "./site#deploy-pages",
        ])
        .status()
        .unwrap();
    assert!(status.success());

    let simit_toml = read(&temp.path().join("simit.toml"));
    assert!(simit_toml.contains("site_output = \"./site#site\""));
    assert!(simit_toml.contains("deploy_app = \"./site#deploy-pages\""));

    let check = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args(["init", "ci", "--platform", "forgejo", "--check"])
        .status()
        .unwrap();
    assert!(check.success());

    let pages = read(&temp.path().join(".forgejo/workflows/pages.yaml"));
    assert!(pages.contains("nix build ./site#site --out-link result-pages-site"));
    assert!(pages.contains("DEPLOY_REMOTE=pages-origin nix run ./site#deploy-pages"));
}

#[test]
fn forgejo_nix_can_generate_vscode_publish_workflow_with_file_env_pats() {
    let temp = init_package(true);
    fs::write(
        temp.path().join("simit.toml"),
        r#"[ci]
runtime = "nix"
runner = "atlas-nix-trusted"

[vscode]
extension_dir = "pkl-lsp-vscode"
runner = "atlas-nix-trusted"
codeberg_repo = "caniko/pkl-lsp"
codeberg_token_secret = "codeberg_token"
pat_source = "file-env"
vsce_pat_file_env = "VSCE_PAT_FILE"
ovsx_pat_file_env = "OVSX_PAT_FILE"
cargo_package = "pkl-lsp-server"
prepublish_commands = ["nix flake check --no-build"]
"#,
    )
    .unwrap();

    let status = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args([
            "init",
            "ci",
            "--platform",
            "forgejo",
            "--runtime",
            "nix",
            "--with-vscode",
        ])
        .status()
        .unwrap();
    assert!(status.success());

    let workflow = read(
        &temp
            .path()
            .join(".forgejo/workflows/publish-vscode-extension.yaml"),
    );
    assert_yaml_parses(&workflow);
    assert!(workflow.contains("# Generated by simit."));
    assert!(workflow.contains("name: Publish VS Code Extension"));
    let parsed: serde_yaml::Value = serde_yaml::from_str(&workflow).unwrap();
    let steps = parsed["jobs"]["publish"]["steps"].as_sequence().unwrap();
    let verification = steps
        .iter()
        .position(|step| {
            step["name"].as_str() == Some("Validate release tag and extension version")
        })
        .unwrap();
    let credentials = steps
        .iter()
        .position(|step| step["name"].as_str() == Some("Validate publish credentials"))
        .unwrap();
    assert!(verification < credentials);
    assert!(steps[..=verification].iter().all(|step| {
        !serde_yaml::to_string(&step["env"])
            .unwrap()
            .contains("secrets.")
    }));
    assert!(workflow.contains("tags: [\"[0-9]*.[0-9]*.[0-9]*\"]"));
    assert!(workflow.contains("runs-on: atlas-nix-trusted"));
    assert!(workflow.contains("CODEBERG_TOKEN: ${{ secrets.codeberg_token }}"));
    assert!(workflow.contains("file_env=VSCE_PAT_FILE"));
    assert!(workflow.contains("file_env=OVSX_PAT_FILE"));
    assert!(workflow.contains(
        "VSCE_PUBLISHER=$(nix shell nixpkgs#jq -c jq -r '.publisher' pkl-lsp-vscode/package.json)"
    ));
    assert!(workflow.contains(
        "nix develop -c npx --yes @vscode/vsce verify-pat \"$VSCE_PUBLISHER\" --pat \"$VSCE_PUBLISH_PAT\""
    ));
    assert!(workflow.contains("https://aka.ms/vsm-create-publisher"));
    assert!(!workflow.contains("secrets.VSCE_PAT"));
    assert!(!workflow.contains("secrets.OVSX_PAT"));
    assert!(!workflow.contains("skipping VS Code"));
    assert!(!workflow.contains("skipping Open VSX"));
    assert!(workflow.contains("git verify-tag \"$GITHUB_REF_NAME\""));
    assert!(workflow.contains(
        "cargo_metadata=$(nix shell nixpkgs#cargo -c cargo metadata --no-deps --format-version 1)"
    ));
    assert!(workflow.contains("nix shell nixpkgs#jq -c jq -r --arg name pkl-lsp-server"));
    assert!(workflow.contains(
        "extension_version=$(nix shell nixpkgs#jq -c jq -r '.version' pkl-lsp-vscode/package.json)"
    ));
    assert!(workflow.contains("nix shell nixpkgs#jq -c jq -r '.id // empty'"));
    assert!(workflow.contains(
        "existing_ids=$(printf '%s' \"$release_json\" | nix shell nixpkgs#jq -c jq -r --arg name \"$name\" '.assets[]? | select(.name == $name) | .id')"
    ));
    assert!(workflow.contains(
        "curl --fail --silent --show-error --request DELETE --header \"$auth_header\" \"$api/repos/$repo/releases/$release_id/assets/$asset_id\" >/dev/null"
    ));
    assert!(workflow.contains("nix flake check --no-build"));
    assert!(workflow.contains(
        "nix develop -c npx --yes @vscode/vsce publish --packagePath release/*.vsix --pat \"$PUBLISH_PAT\" --skip-duplicate"
    ));
    assert!(workflow.contains("Verify VS Code Marketplace visibility"));
    assert!(workflow.contains(
        "nix develop -c npm --prefix \"$diag_dir\" install --silent azure-devops-node-api@15.1.2 >/dev/null"
    ));
    assert!(workflow.contains(
        "Marketplace extension is missing Public flag; setting it for ${publisher}.${extension}"
    ));
    assert!(
        workflow
            .contains("https://marketplace.visualstudio.com/_apis/public/gallery/extensionquery")
    );
    assert!(
        workflow.contains("$EXTENSION_ID is visible in the public VS Code Marketplace Gallery API")
    );
    assert!(workflow.contains("Verify VS Code Marketplace signatures"));
    assert!(workflow.contains("Microsoft.VisualStudio.Services.VSIXPackage"));
    assert!(workflow.contains("Microsoft.VisualStudio.Services.VsixSignature"));
    assert!(workflow.contains(".signature.manifest"));
    assert!(workflow.contains(".signature.p7s"));
    assert!(workflow.contains("nix shell nixpkgs#unzip -c unzip -q \"$signature_zip\""));
    assert!(workflow.contains(
        "nix develop -c npx --yes @vscode/vsce@latest verify-signature --packagePath \"$package_path\" --manifestPath \"$manifest_path\" --signaturePath \"$signature_path\""
    ));
    assert!(workflow.contains(
        "OVSX_NAMESPACE=$(nix shell nixpkgs#jq -c jq -r '.publisher' pkl-lsp-vscode/package.json)"
    ));
    assert!(workflow.contains(
        "nix develop -c npx --yes ovsx create-namespace \"$OVSX_NAMESPACE\" --pat \"$PUBLISH_PAT\" || true"
    ));
    assert!(workflow.contains(
        "nix develop -c npx --yes ovsx publish --packagePath release/*.vsix --pat \"$PUBLISH_PAT\" --skip-duplicate"
    ));
    #[cfg(unix)]
    verify_editor_publish_package_arguments(temp.path(), &parsed);

    let check = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args(["init", "ci", "--platform", "forgejo", "--check"])
        .status()
        .unwrap();
    assert!(check.success());
}

#[test]
fn github_nix_can_generate_vscode_publish_workflow_with_marketplace_environment() {
    for (configured, expected) in [
        (None, "simit-marketplace"),
        (Some("release-marketplace"), "release-marketplace"),
    ] {
        let temp = init_package(true);
        let environment = configured
            .map(|name| format!("environment = \"{name}\"\n"))
            .unwrap_or_default();
        fs::write(
            temp.path().join("simit.toml"),
            format!(
                r#"[ci]
runtime = "nix"

[vscode]
extension_dir = "pkl-lsp-vscode"
pat_source = "actions-secret"
cargo_package = "pkl-lsp-server"
prepublish_commands = ["nix flake check --no-build"]
{environment}"#
            ),
        )
        .unwrap();

        let output = simit_with_user_config(temp.path())
            .current_dir(temp.path())
            .args([
                "init",
                "ci",
                "--platform",
                "github",
                "--runtime",
                "nix",
                "--with-vscode",
            ])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");

        let workflow = read(
            &temp
                .path()
                .join(".github/workflows/publish-vscode-extension.yaml"),
        );
        assert_yaml_parses(&workflow);
        let parsed: serde_yaml::Value = serde_yaml::from_str(&workflow).unwrap();
        let publish = &parsed["jobs"]["publish"];
        assert_eq!(publish["runs-on"].as_str(), Some("ubuntu-24.04"));
        assert_eq!(publish["environment"]["name"].as_str(), Some(expected));
        assert_eq!(publish["permissions"]["contents"].as_str(), Some("write"));
        assert_eq!(
            publish["steps"]
                .as_sequence()
                .unwrap()
                .iter()
                .filter(|step| step["name"] == "Upload release assets to the GitHub release")
                .count(),
            1
        );
        assert!(workflow.contains("tags: [\"[0-9]*.[0-9]*.[0-9]*\"]"));
        assert!(workflow.contains("git verify-tag \"$GITHUB_REF_NAME\""));
        assert!(workflow.contains("nix flake check --no-build"));
        assert!(workflow.contains("VSCE_PAT_FROM_SECRET: ${{ secrets.VSCE_PAT }}"));
        assert!(workflow.contains("OVSX_PAT_FROM_SECRET: ${{ secrets.OVSX_PAT }}"));
        assert!(!workflow.contains("CODEBERG_TOKEN"));
        assert!(!workflow.contains("codeberg_token"));
        assert!(!workflow.contains("api/repos"));
        assert!(!workflow.contains("Upload Codeberg release assets"));
        assert!(workflow.contains(
            "gh release upload \"$tag\" \"${assets[@]}\" --clobber --repo \"$GITHUB_REPOSITORY\""
        ));
        assert!(workflow.contains("gh release view \"$tag\" --repo \"$GITHUB_REPOSITORY\""));
        assert!(workflow.contains("the release workflow creates it"));
        assert!(workflow.contains(&format!(
            "uses: {}",
            simit::render::ci::github_action_ref("cachix/install-nix-action", "v31.11.1")
        )));
        assert!(workflow.contains(
            "nix develop -c npx --yes @vscode/vsce publish --packagePath release/*.vsix --pat \"$PUBLISH_PAT\" --skip-duplicate"
        ));
        assert!(workflow.contains(
            "nix develop -c npx --yes ovsx publish --packagePath release/*.vsix --pat \"$PUBLISH_PAT\" --skip-duplicate"
        ));
        #[cfg(unix)]
        verify_editor_publish_package_arguments(temp.path(), &parsed);
        #[cfg(unix)]
        verify_github_release_upload(temp.path(), &parsed);

        let check = simit_with_user_config(temp.path())
            .current_dir(temp.path())
            .args(["init", "ci", "--platform", "github", "--check"])
            .output()
            .unwrap();
        assert!(check.status.success(), "{check:?}");
    }
}

#[cfg(unix)]
#[test]
fn vscode_publishers_use_configured_release_tag_prefix() {
    for platform in ["github", "forgejo"] {
        for prefix in ["", "v"] {
            let temp = init_package(true);
            fs::write(temp.path().join("simit.toml"), format!(
                "[ci]\nruntime='nix'\n[release]\ntag_prefix='{prefix}'\n[vscode]\ncodeberg_repo='example/extension'\n"
            )).unwrap();
            let output = simit_with_user_config(temp.path())
                .current_dir(temp.path())
                .args([
                    "init",
                    "ci",
                    "--platform",
                    platform,
                    "--runtime",
                    "nix",
                    "--with-vscode",
                ])
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            let directory = if platform == "github" {
                ".github"
            } else {
                ".forgejo"
            };
            let output = simit_with_user_config(temp.path())
                .current_dir(temp.path())
                .args(["init", "ci", "--check"])
                .output()
                .unwrap();
            assert!(output.status.success(), "{platform}/{prefix}: {output:?}");
            let workflow = read(&temp.path().join(format!(
                "{directory}/workflows/publish-vscode-extension.yaml"
            )));
            let doc: serde_yaml::Value = serde_yaml::from_str(&workflow).unwrap();
            assert_eq!(
                doc["on"]["push"]["tags"][0],
                format!("{prefix}[0-9]*.[0-9]*.[0-9]*")
            );
            let script = doc["jobs"]["publish"]["steps"]
                .as_sequence()
                .unwrap()
                .iter()
                .find(|step| step["name"] == "Validate release tag and extension version")
                .unwrap()["run"]
                .as_str()
                .unwrap();
            let version_script = script.split("git_fetch()").next().unwrap();
            for tag in ["1.2.3", "v1.2.3", "vv1.2.3", "branch"] {
                let output = Command::new("bash")
                    .args([
                        "-c",
                        &format!("{version_script}\ntest \"$VERSION\" = 1.2.3"),
                    ])
                    .env("GITHUB_REF_NAME", tag)
                    .output()
                    .unwrap();
                assert_eq!(
                    output.status.success(),
                    tag == format!("{prefix}1.2.3"),
                    "{platform}/{prefix}/{tag}: {output:?}"
                );
            }
        }
    }
}

#[cfg(unix)]
#[test]
fn vscode_signed_tag_names_reject_component_aliases_before_credentials() {
    let key = TempDir::new().unwrap();
    let output = Command::new("gpg")
        .env("GNUPGHOME", key.path())
        .args([
            "--batch",
            "--pinentry-mode",
            "loopback",
            "--passphrase",
            "",
            "--quick-generate-key",
            "Extension fixture <extension@example.invalid>",
            "ed25519",
            "sign",
            "0",
        ])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    for platform in ["github", "forgejo"] {
        for prefix in ["", "v"] {
            let temp = init_package(true);
            let root = temp.path();
            fs::write(root.join("simit.toml"), format!("[ci]\nruntime='nix'\n[release]\ntag_prefix='{prefix}'\n[vscode]\ncodeberg_repo='example/extension'\n")).unwrap();
            let output = simit_with_user_config(root)
                .current_dir(root)
                .args([
                    "init",
                    "ci",
                    "--platform",
                    platform,
                    "--runtime",
                    "nix",
                    "--with-vscode",
                ])
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            let dir = if platform == "github" {
                ".github"
            } else {
                ".forgejo"
            };
            let doc: serde_yaml::Value = serde_yaml::from_str(&read(
                &root.join(format!("{dir}/workflows/publish-vscode-extension.yaml")),
            ))
            .unwrap();
            let steps = doc["jobs"]["publish"]["steps"].as_sequence().unwrap();
            let validation = steps
                .iter()
                .position(|step| step["name"] == "Validate release tag and extension version")
                .unwrap();
            let credentials = steps
                .iter()
                .position(|step| step["name"] == "Validate publish credentials")
                .unwrap();
            assert!(validation < credentials);
            let script = steps[validation]["run"].as_str().unwrap();
            let (_, signature_boundary) = script.split_once("git verify-tag").unwrap();
            let signature_boundary = signature_boundary
                .split("extension_version=")
                .next()
                .unwrap();
            let git = |args: &[&str]| {
                let output = Command::new("git")
                    .current_dir(root)
                    .env("GNUPGHOME", key.path())
                    .args([
                        "-c",
                        "user.name=Extension fixture",
                        "-c",
                        "user.email=extension@example.invalid",
                        "-c",
                        "user.signingkey=extension@example.invalid",
                    ])
                    .args(args)
                    .output()
                    .unwrap();
                assert!(output.status.success(), "{output:?}");
                output
            };
            git(&["init"]);
            git(&["add", "src", "Cargo.toml", "flake.nix", "simit.toml"]);
            git(&["commit", "-m", "fixture"]);
            git(&["tag", "-s", "component-a/v0.1.0", "-m", "component release"]);
            let object =
                String::from_utf8(git(&["rev-parse", "refs/tags/component-a/v0.1.0"]).stdout)
                    .unwrap();
            let tag = format!("{prefix}0.1.0");
            git(&["update-ref", &format!("refs/tags/{tag}"), object.trim()]);
            git(&["verify-tag", &format!("refs/tags/{tag}")]);
            let validate = || {
                Command::new("bash")
                    .current_dir(root)
                    .env("GNUPGHOME", key.path())
                    .env("GITHUB_REF_NAME", &tag)
                    .args([
                        "-euo",
                        "pipefail",
                        "-c",
                        &format!("git verify-tag{signature_boundary}\nprintf validated > admitted"),
                    ])
                    .output()
                    .unwrap()
            };
            let output = validate();
            assert!(!output.status.success(), "{platform}/{prefix}: {output:?}");
            assert!(!root.join("admitted").exists());
            git(&["tag", "-s", "-f", &tag, "-m", "correct release"]);
            let output = validate();
            assert!(output.status.success(), "{output:?}");
            assert!(root.join("admitted").exists());
        }
    }
}

#[test]
fn forgejo_nix_can_generate_jetbrains_publish_workflow() {
    let temp = init_package(true);
    let plugin_xml = temp
        .path()
        .join("example-jetbrains/src/main/resources/META-INF");
    fs::create_dir_all(&plugin_xml).unwrap();
    fs::write(
        plugin_xml.join("plugin.xml"),
        "<idea-plugin><id>com.example.demo</id></idea-plugin>\n",
    )
    .unwrap();
    fs::write(
        temp.path().join("simit.toml"),
        r#"[ci]
runtime = "nix"
runner = "atlas-nix-trusted"

[jetbrains]
        plugin_dir = "example-jetbrains"
plugin_xml_id = "com.example.demo"
package_installable = ".#jetbrains-plugin"
runner = "atlas-nix-trusted"
credential_source = "file-env"
prepublish_commands = ["nix flake check --no-build"]
"#,
    )
    .unwrap();

    let status = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args([
            "init",
            "ci",
            "--platform",
            "forgejo",
            "--runtime",
            "nix",
            "--with-jetbrains",
        ])
        .status()
        .unwrap();
    assert!(status.success());

    let workflow = read(
        &temp
            .path()
            .join(".forgejo/workflows/publish-jetbrains-plugin.yaml"),
    );
    assert_yaml_parses(&workflow);
    assert!(workflow.contains("name: Publish JetBrains Plugin"));
    assert!(workflow.contains("runs-on: atlas-nix-trusted"));
    assert!(workflow.contains("INSTALLABLE: .#jetbrains-plugin"));
    assert!(workflow.contains("tags: [\"[0-9]*.[0-9]*.[0-9]*\"]"));
    assert!(workflow.contains("  workflow_dispatch:\n    inputs:\n      version:"));
    assert!(workflow.contains("VERSION=\"$DISPATCH_VERSION\""));
    assert!(workflow.contains("VERSION=\"$TAG_LABEL\""));
    assert!(workflow.contains("<id>$PLUGIN_XML_ID</id>"));
    assert!(workflow.contains("CERTIFICATE_CHAIN_FILE=\"$RUNNER_TEMP/certificate-chain.pem\""));
    assert!(workflow.contains(
        "nix shell nixpkgs#gradle_9 nixpkgs#jdk21 -c gradle --no-daemon -x buildPlugin signPlugin verifyPluginSignature"
    ));
    assert!(workflow.contains("-F \"xmlId=$PLUGIN_XML_ID\""));
    assert!(
        workflow
            .contains("-F \"file=@$RUNNER_TEMP/jetbrains-plugin-signed.zip;type=application/zip\"")
    );
    assert!(workflow.contains("name: example-jetbrains-${{ github.ref_name }}"));
    let yaml: serde_yaml::Value = serde_yaml::from_str(&workflow).unwrap();
    let upload = yaml["jobs"]["publish"]["steps"]
        .as_sequence()
        .unwrap()
        .iter()
        .find(|step| step["name"] == "Publish to JetBrains Marketplace")
        .unwrap();
    assert_eq!(upload["env"]["CHANNEL"].as_str(), Some(""));
    assert!(workflow.contains("jetbrains-plugin-archive-name"));
    assert!(!workflow.contains("pluginId="));
    assert!(!workflow.contains("pkl-lsp-jetbrains"));
    assert!(workflow.contains("upload-artifact"));
    assert!(!workflow.contains("secrets.JETBRAINS_MARKETPLACE_TOKEN"));
    #[cfg(unix)]
    verify_jetbrains_signed_archive_selection(temp.path(), &yaml);
}

#[cfg(unix)]
#[test]
fn github_nix_can_generate_jetbrains_publish_workflow_with_marketplace_environment() {
    let temp = init_package(true);
    let plugin_xml = temp
        .path()
        .join("example-jetbrains/src/main/resources/META-INF");
    fs::create_dir_all(&plugin_xml).unwrap();
    fs::write(
        plugin_xml.join("plugin.xml"),
        "<idea-plugin><id>com.example.demo</id></idea-plugin>\n",
    )
    .unwrap();
    fs::write(
        temp.path().join("example-jetbrains/gradle.properties"),
        "pluginVersion=0.1.0\n",
    )
    .unwrap();
    fs::write(
        temp.path().join("simit.toml"),
        r#"[ci]
runtime = "nix"

[jetbrains]
plugin_dir = "example-jetbrains"
plugin_xml_id = "com.example.demo"
package_installable = ".#jetbrains-plugin"
cargo_package = "demo"
credential_source = "actions-secret"
prepublish_commands = ["nix flake check --no-build"]
"#,
    )
    .unwrap();

    let output = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args([
            "init",
            "ci",
            "--platform",
            "github",
            "--runtime",
            "nix",
            "--with-jetbrains",
        ])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");

    let workflow = read(
        &temp
            .path()
            .join(".github/workflows/publish-jetbrains-plugin.yaml"),
    );
    assert_yaml_parses(&workflow);
    let parsed: serde_yaml::Value = serde_yaml::from_str(&workflow).unwrap();
    let publish = &parsed["jobs"]["publish"];
    assert_eq!(publish["runs-on"].as_str(), Some("ubuntu-24.04"));
    assert_eq!(
        publish["environment"]["name"].as_str(),
        Some("simit-marketplace")
    );
    assert_eq!(publish["permissions"]["contents"].as_str(), Some("read"));
    assert!(workflow.contains("tags: [\"[0-9]*.[0-9]*.[0-9]*\"]"));
    assert!(workflow.contains("nix flake check --no-build"));
    assert!(
        workflow
            .contains("MARKETPLACE_TOKEN_FROM_SECRET: ${{ secrets.JETBRAINS_MARKETPLACE_TOKEN }}")
    );
    assert!(
        workflow
            .contains("CERTIFICATE_CHAIN_FROM_SECRET: ${{ secrets.JETBRAINS_CERTIFICATE_CHAIN }}")
    );
    assert!(workflow.contains("PRIVATE_KEY_FROM_SECRET: ${{ secrets.JETBRAINS_PRIVATE_KEY }}"));
    assert!(workflow.contains(
        "PRIVATE_KEY_PASSWORD_FROM_SECRET: ${{ secrets.JETBRAINS_PRIVATE_KEY_PASSWORD }}"
    ));
    assert!(workflow.contains("test \"$cargo_version\" = \"$VERSION\""));
    assert!(workflow.contains("INSTALLABLE: .#jetbrains-plugin"));
    assert!(workflow.contains(
        "nix shell nixpkgs#gradle_9 nixpkgs#jdk21 -c gradle --no-daemon -x buildPlugin signPlugin verifyPluginSignature"
    ));
    assert!(workflow.contains("-F \"xmlId=$PLUGIN_XML_ID\""));
    assert!(!workflow.contains("JETBRAINS_MARKETPLACE_TOKEN_FILE"));
    assert!(!workflow.contains("Upload Codeberg release assets"));
    assert!(!workflow.contains("gh release upload"));
    assert!(workflow.contains(&format!(
        "uses: {}",
        simit::render::ci::github_action_ref("cachix/install-nix-action", "v31.11.1")
    )));
    #[cfg(unix)]
    verify_jetbrains_signed_archive_selection(temp.path(), &parsed);

    let check = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args(["init", "ci", "--platform", "github", "--check"])
        .output()
        .unwrap();
    assert!(check.status.success(), "{check:?}");
}

#[cfg(unix)]
#[test]
fn jetbrains_publishers_enforce_configured_release_prefix() {
    for platform in ["github", "forgejo"] {
        for prefix in ["", "v"] {
            let temp = init_package(true);
            let root = temp.path();
            fs::create_dir_all(root.join("plugin/src/main/resources/META-INF")).unwrap();
            fs::write(
                root.join("plugin/src/main/resources/META-INF/plugin.xml"),
                "<idea-plugin><id>com.example.demo</id></idea-plugin>",
            )
            .unwrap();
            fs::write(
                root.join("plugin/gradle.properties"),
                "pluginVersion=0.1.0\n",
            )
            .unwrap();
            fs::write(root.join("simit.toml"), format!("[ci]\nruntime='nix'\n[release]\ntag_prefix='{prefix}'\n[jetbrains]\nplugin_dir='plugin'\nplugin_xml_id='com.example.demo'\npackage_installable='.#plugin'\n")).unwrap();
            let output = simit_with_user_config(root)
                .current_dir(root)
                .args([
                    "init",
                    "ci",
                    "--platform",
                    platform,
                    "--runtime",
                    "nix",
                    "--with-jetbrains",
                ])
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            let dir = if platform == "github" {
                ".github"
            } else {
                ".forgejo"
            };
            let workflow: serde_yaml::Value = serde_yaml::from_str(&read(
                &root.join(format!("{dir}/workflows/publish-jetbrains-plugin.yaml")),
            ))
            .unwrap();
            assert_eq!(
                workflow["on"]["push"]["tags"],
                serde_yaml::to_value(vec![format!("{prefix}[0-9]*.[0-9]*.[0-9]*")]).unwrap()
            );
            let steps = workflow["jobs"]["publish"]["steps"].as_sequence().unwrap();
            let script = steps
                .iter()
                .find(|s| s["name"] == "Validate plugin version and metadata")
                .unwrap()["run"]
                .as_str()
                .unwrap();
            for (label, dispatch, success) in [
                (format!("{prefix}0.1.0"), "", true),
                (
                    if prefix.is_empty() { "v0.1.0" } else { "0.1.0" }.to_owned(),
                    "",
                    false,
                ),
                ("trunk".to_owned(), "0.1.0", true),
            ] {
                let output = Command::new("bash")
                    .current_dir(root)
                    .env("TAG_LABEL", &label)
                    .env("DISPATCH_VERSION", dispatch)
                    .env("PLUGIN_DIR", "plugin")
                    .env("PLUGIN_XML_ID", "com.example.demo")
                    .env("GITHUB_ENV", root.join("environment"))
                    .args(["-c", script])
                    .output()
                    .unwrap();
                assert_eq!(
                    output.status.success(),
                    success,
                    "{platform}/{prefix}/{label}: {output:?}"
                );
            }
        }
    }
}

#[cfg(unix)]
fn verify_github_release_upload(root: &Path, yaml: &serde_yaml::Value) {
    use std::os::unix::fs::PermissionsExt;

    let bin = root.join("gh-bin");
    fs::create_dir_all(&bin).unwrap();
    let gh = bin.join("gh");
    fs::write(
        &gh,
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$GH_CALLS\"\nif [ \"$1\" = release ] && [ \"$2\" = view ]; then\n  exit \"${GH_VIEW_EXIT:-0}\"\nfi\nexit 0\n",
    )
    .unwrap();
    fs::set_permissions(&gh, fs::Permissions::from_mode(0o755)).unwrap();
    let sleep = bin.join("sleep");
    fs::write(&sleep, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&sleep, fs::Permissions::from_mode(0o755)).unwrap();
    let path = std::env::join_paths(
        std::iter::once(bin).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let release = root.join("release");
    fs::create_dir_all(&release).unwrap();
    fs::write(release.join("plugin.vsix"), "fixture").unwrap();

    let script = yaml["jobs"]["publish"]["steps"]
        .as_sequence()
        .unwrap()
        .iter()
        .find(|step| step["name"] == "Upload release assets to the GitHub release")
        .unwrap()["run"]
        .as_str()
        .unwrap();
    let calls = root.join("gh-calls");
    let run = |view_exit: &str| {
        fs::write(&calls, "").unwrap();
        Command::new("bash")
            .args(["-c", script])
            .current_dir(root)
            .env("PATH", &path)
            .env("GITHUB_REF_NAME", "0.1.0")
            .env("GITHUB_REPOSITORY", "example/demo")
            .env("GH_CALLS", &calls)
            .env("GH_VIEW_EXIT", view_exit)
            .output()
            .unwrap()
    };

    let created = run("0");
    assert!(created.status.success(), "{created:?}");
    let recorded = fs::read_to_string(&calls).unwrap();
    let upload = recorded
        .lines()
        .find(|line| line.starts_with("release upload "))
        .unwrap_or_else(|| panic!("no gh release upload call in {recorded}"));
    assert!(upload.starts_with("release upload 0.1.0 "), "{upload}");
    assert!(upload.contains("release/plugin.vsix"), "{upload}");
    assert!(
        upload.ends_with("--clobber --repo example/demo"),
        "{upload}"
    );

    let missing = run("1");
    assert!(!missing.status.success(), "{missing:?}");
    let recorded = fs::read_to_string(&calls).unwrap();
    assert_eq!(recorded.lines().count(), 12, "{recorded}");
    assert!(
        String::from_utf8_lossy(&missing.stderr)
            .contains("the GitHub release of 0.1.0 does not exist"),
        "{missing:?}"
    );
}

#[cfg(unix)]
fn verify_editor_publish_package_arguments(root: &Path, yaml: &serde_yaml::Value) {
    use std::os::unix::fs::PermissionsExt;

    let bin = root.join("publisher-bin");
    fs::create_dir_all(&bin).unwrap();
    let nix = bin.join("nix");
    fs::write(
        &nix,
        "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"$PUBLISH_ARGUMENTS\"\n",
    )
    .unwrap();
    fs::set_permissions(&nix, fs::Permissions::from_mode(0o755)).unwrap();
    let release = root.join("release");
    fs::create_dir(&release).unwrap();
    let names = [
        "universal",
        "linux-x64",
        "linux-arm64",
        "darwin-x64",
        "darwin-arm64",
        "win32-x64",
    ];
    for name in names {
        fs::write(release.join(format!("plugin-{name}.vsix")), "fixture").unwrap();
    }
    let path = std::env::join_paths(
        std::iter::once(bin).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    for publisher in ["@vscode/vsce", "ovsx"] {
        let script = yaml["jobs"]["publish"]["steps"]
            .as_sequence()
            .unwrap()
            .iter()
            .filter_map(|step| step["run"].as_str())
            .flat_map(str::lines)
            .find(|line| line.contains(&format!("{publisher} publish ")))
            .unwrap();
        let arguments = root.join("publisher-arguments");
        let result = Command::new("bash")
            .args(["-c", script])
            .current_dir(root)
            .env("PATH", &path)
            .env("PUBLISH_PAT", "fixture-not-a-token")
            .env("PUBLISH_ARGUMENTS", &arguments)
            .output()
            .unwrap();
        assert!(result.status.success(), "{publisher}: {result:?}");
        let arguments = fs::read_to_string(arguments).unwrap();
        let args = arguments.lines().collect::<Vec<_>>();
        let start = args.iter().position(|arg| *arg == "--packagePath").unwrap() + 1;
        let end = args.iter().position(|arg| *arg == "--pat").unwrap();
        assert_eq!(end - start, 6, "{publisher}: {args:?}");
        for name in names {
            assert!(args[start..end].contains(&format!("release/plugin-{name}.vsix").as_str()));
        }
    }
}

#[cfg(unix)]
fn verify_jetbrains_signed_archive_selection(root: &Path, yaml: &serde_yaml::Value) {
    use std::os::unix::fs::PermissionsExt;

    let script = yaml["jobs"]["publish"]["steps"]
        .as_sequence()
        .unwrap()
        .iter()
        .find(|step| step["name"] == "Sign plugin")
        .unwrap()["run"]
        .as_str()
        .unwrap()
        .replace(
            "${{ github.event.inputs.version || github.ref_name }}",
            "1.0.0",
        );
    assert!(script.contains("verify.inputArchiveFile.set(sign.signedArchiveFile)"));
    assert!(script.contains("sign.signedArchiveFile.get().asFile"));
    let bin = root.join("signer-bin");
    fs::create_dir_all(&bin).unwrap();
    let nix = bin.join("nix");
    fs::write(&nix, r#"#!/bin/sh
set -eu
case "$*" in
  *'--init-script '*) ;;
  *) exit 1;;
esac
case "$SIGNED_ARCHIVE_CASE" in
  default) signed="$PWD/build/distributions/pkl-lsp-1.0.0-signed.zip";;
  override) signed="$PWD/custom outputs/verified.zip";;
  missing) signed="$PWD/missing.zip";;
  ambiguous) printf 'first.zip\nsecond.zip\n' > "$RUNNER_TEMP/jetbrains-plugin-signed-path"; exit 0;;
  unsigned) signed="$PWD/build/distributions/pkl-lsp-1.0.0.zip";;
esac
if [ "$SIGNED_ARCHIVE_CASE" != missing ] && [ "$SIGNED_ARCHIVE_CASE" != unsigned ]; then
  mkdir -p "$(dirname "$signed")"
  printf 'verified signed fixture' > "$signed"
fi
printf '%s\n' "$signed" > "$RUNNER_TEMP/jetbrains-plugin-signed-path"
"#).unwrap();
    fs::set_permissions(&nix, fs::Permissions::from_mode(0o755)).unwrap();
    let path = std::env::join_paths(
        std::iter::once(bin).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    for (case, accepted) in [
        ("default", true),
        ("override", true),
        ("missing", false),
        ("ambiguous", false),
        ("unsigned", false),
    ] {
        let temp = tempfile::tempdir().unwrap();
        fs::write(
            temp.path().join("jetbrains-plugin-unsigned.zip"),
            "unsigned fixture",
        )
        .unwrap();
        fs::write(
            temp.path().join("jetbrains-plugin-archive-name"),
            "pkl-lsp-1.0.0.zip\n",
        )
        .unwrap();
        fs::write(temp.path().join("private-key-password"), "fixture-password").unwrap();
        let plugin = root.join(format!("signing-{case}"));
        fs::create_dir_all(&plugin).unwrap();
        let result = Command::new("bash")
            .args(["-c", &script])
            .current_dir(root)
            .env("PATH", &path)
            .env("PLUGIN_DIR", plugin)
            .env("RUNNER_TEMP", temp.path())
            .env("SIGNED_ARCHIVE_CASE", case)
            .output()
            .unwrap();
        assert_eq!(result.status.success(), accepted, "{case}: {result:?}");
        let output = temp.path().join("jetbrains-plugin-signed.zip");
        assert_eq!(output.exists(), accepted);
        if accepted {
            assert_eq!(
                fs::read_to_string(output).unwrap(),
                "verified signed fixture"
            );
        }
    }
}

#[test]
fn forgejo_nix_runtime_uses_devshell_quality_tools_without_cargo_install() {
    let temp = init_package(true);

    let status = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args([
            "init",
            "ci",
            "--platform",
            "forgejo",
            "--runtime",
            "nix",
            "--with-audit",
            "--with-deny",
        ])
        .status()
        .unwrap();
    assert!(status.success());

    let ci = read(&temp.path().join(".forgejo/workflows/ci.yaml"));
    assert!(ci.contains("      - name: Check cargo-audit tool\n"));
    assert!(ci.contains("run: nix develop -c cargo-audit --version"));
    assert!(ci.contains("      - name: Check cargo-deny tool\n"));
    assert!(ci.contains("run: nix develop -c cargo-deny --version"));
    assert!(!ci.contains("nix develop -c cargo install cargo-audit"));
    assert!(!ci.contains("nix develop -c cargo install cargo-deny"));
}

#[test]
fn forgejo_nix_with_om_ci_replace_emits_om_ci_step() {
    let temp = init_package(true);

    let status = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args([
            "init",
            "ci",
            "--platform",
            "forgejo",
            "--runtime",
            "nix",
            "--with-om-ci",
            "--with-docs",
            "--publish-crates",
        ])
        .status()
        .unwrap();
    assert!(status.success());

    let ci = read(&temp.path().join(".forgejo/workflows/ci.yaml"));
    assert!(ci.contains("OMNIX_REF:"));
    assert!(ci.contains("nix run \"$OMNIX_REF\" -- ci run"));
    assert!(ci.contains("run: nix develop .#docs -c cargo doc --no-deps --all-features"));
    assert!(!ci.contains("run: nix develop -c cargo doc --no-deps --all-features"));
    assert!(!ci.ends_with("\n\n"));
    assert!(!ci.contains("run: nix flake check"));
    assert!(!ci.contains("nix develop -c cargo test"));
    assert!(!ci.contains("nix develop -c cargo clippy"));
    assert!(!ci.contains("nix develop -c cargo package"));

    let publish = read(&temp.path().join(".forgejo/workflows/publish-crate.yaml"));
    assert!(publish.contains("OMNIX_REF:"));
    assert!(publish.contains("nix run \"$OMNIX_REF\" -- ci run"));
    assert!(
        publish.contains(r"$(cargo pkgid -p demo | awk -F'[#@]' 'NF > 1 {print $NF}' | tail -n 1")
    );
    assert!(publish.contains("nix develop -c cargo publish --dry-run"));
    assert!(!publish.contains("run: nix flake check"));
    assert!(!publish.contains("nix develop -c cargo test"));
    assert!(!publish.contains("nix develop -c cargo clippy"));
}

#[test]
fn forgejo_nix_with_om_ci_augment_keeps_legacy_steps() {
    let temp = init_package(true);

    let status = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args([
            "init",
            "ci",
            "--platform",
            "forgejo",
            "--runtime",
            "nix",
            "--om-ci-augment",
        ])
        .status()
        .unwrap();
    assert!(status.success());

    let ci = read(&temp.path().join(".forgejo/workflows/ci.yaml"));
    assert!(ci.contains("OMNIX_REF:"));
    assert!(ci.contains("nix run \"$OMNIX_REF\" -- ci run"));
    assert!(ci.contains("run: nix flake check"));
    assert!(ci.contains("nix develop -c cargo test"));
    assert!(
        ci.contains("nix develop -c cargo clippy --all-targets --all-features -- --deny warnings")
    );
}

#[test]
fn forgejo_nix_msrv_uses_and_verifies_the_msrv_devshell_toolchain() {
    let temp = init_package(true);

    let status = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args([
            "init",
            "ci",
            "--platform",
            "forgejo",
            "--runtime",
            "nix",
            "--with-msrv",
        ])
        .status()
        .unwrap();
    assert!(status.success());

    let ci = read(&temp.path().join(".forgejo/workflows/ci.yaml"));
    assert!(ci.contains("nix develop .#msrv -c rustc --version"));
    assert!(ci.contains("= '1.85.0'"));
    assert!(ci.contains("nix develop .#msrv -c cargo check --all-targets --all-features"));
    assert!(!ci.contains("cargo +1.85 check"));
}

#[test]
fn github_nix_with_om_ci_replace_keeps_install_nix_action() {
    let temp = init_package(true);

    let status = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args([
            "init",
            "ci",
            "--platform",
            "github",
            "--runtime",
            "nix",
            "--with-om-ci",
        ])
        .status()
        .unwrap();
    assert!(status.success());

    let ci = read(&temp.path().join(".github/workflows/ci.yaml"));
    assert!(ci.contains(&format!(
        "uses: {}",
        simit::render::ci::github_action_ref("cachix/install-nix-action", "v31.11.1")
    )));
    assert!(ci.contains("OMNIX_REF:"));
    assert!(ci.contains("nix run \"$OMNIX_REF\" -- ci run"));
    assert!(!ci.contains("run: nix flake check"));
}

#[test]
fn with_om_ci_without_runtime_nix_fails() {
    let temp = init_package(false);

    let output = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args(["init", "ci", "--with-om-ci", "--platform", "forgejo"])
        .output()
        .unwrap();

    assert!(!output.status.success());
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("--runtime nix"));
}

#[test]
fn omnix_ref_without_om_ci_warns_and_does_not_change_output() {
    let with_ref = init_package(true);
    let without_ref = init_package(true);

    let output = simit_with_user_config(with_ref.path())
        .current_dir(with_ref.path())
        .args([
            "init",
            "ci",
            "--omnix-ref",
            "github:x/y/z",
            "--platform",
            "forgejo",
            "--runtime",
            "nix",
        ])
        .output()
        .unwrap();
    assert!(output.status.success());
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("ignored"));

    let status = simit_with_user_config(without_ref.path())
        .current_dir(without_ref.path())
        .args(["init", "ci", "--platform", "forgejo", "--runtime", "nix"])
        .status()
        .unwrap();
    assert!(status.success());

    assert_eq!(
        read(&with_ref.path().join(".forgejo/workflows/ci.yaml")),
        read(&without_ref.path().join(".forgejo/workflows/ci.yaml"))
    );
}

#[test]
fn project_config_om_ci_matches_cli_flag() {
    let from_config = init_package(true);
    fs::write(
        from_config.path().join("simit.toml"),
        "[ci]\nom_ci = true\n",
    )
    .unwrap();

    let config_status = simit_with_user_config(from_config.path())
        .current_dir(from_config.path())
        .args(["init", "ci", "--platform", "forgejo", "--runtime", "nix"])
        .status()
        .unwrap();
    assert!(config_status.success());

    let from_cli = init_package(true);
    let cli_status = simit_with_user_config(from_cli.path())
        .current_dir(from_cli.path())
        .args([
            "init",
            "ci",
            "--platform",
            "forgejo",
            "--runtime",
            "nix",
            "--with-om-ci",
        ])
        .status()
        .unwrap();
    assert!(cli_status.success());

    assert_eq!(
        read(&from_config.path().join(".forgejo/workflows/ci.yaml")),
        read(&from_cli.path().join(".forgejo/workflows/ci.yaml"))
    );
}

#[test]
fn cli_omnix_ref_beats_project_config() {
    let temp = init_package(true);
    fs::write(
        temp.path().join("simit.toml"),
        r#"[ci]
om_ci = true
omnix_ref = "github:project/pin/v1"
"#,
    )
    .unwrap();

    let status = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args([
            "init",
            "ci",
            "--platform",
            "forgejo",
            "--runtime",
            "nix",
            "--omnix-ref",
            "github:cli/pin/v2",
        ])
        .status()
        .unwrap();
    assert!(status.success());

    let ci = read(&temp.path().join(".forgejo/workflows/ci.yaml"));
    assert!(ci.contains("github:cli/pin/v2"));
    assert!(!ci.contains("github:project/pin/v1"));
}

#[test]
fn user_config_omnix_ref_used_when_no_override() {
    let temp = init_package(true);
    write_user_runner_config_with_omnix_ref(temp.path());

    let mut command = simit();
    let status = command
        .env("XDG_CONFIG_HOME", temp.path().join(".xdg"))
        .current_dir(temp.path())
        .args([
            "init",
            "ci",
            "--platform",
            "forgejo",
            "--runtime",
            "nix",
            "--with-om-ci",
        ])
        .status()
        .unwrap();
    assert!(status.success());

    let ci = read(&temp.path().join(".forgejo/workflows/ci.yaml"));
    assert!(ci.contains("github:user/pin/v3"));
}

#[test]
fn generates_github_plain_cargo_workflows() {
    let temp = init_package(true);

    let status = simit_with_user_config(temp.path())
        .env("HOME", temp.path())
        .current_dir(temp.path())
        .args([
            "init",
            "ci",
            "--platform",
            "github",
            "--with-nextest",
            "--with-audit",
            "--with-deny",
            "--publish-crates",
            "--publish-strategy",
            "members",
        ])
        .status()
        .unwrap();
    assert!(status.success());

    let ci = read(&temp.path().join(".github/workflows/ci.yaml"));
    assert_all_branch_push_trigger(&ci);
    assert!(ci.contains("runs-on: ubuntu-latest"));
    assert!(ci.contains(
        "uses: dtolnay/rust-toolchain@4be7066ada62dd38de10e7b70166bc74ed198c30 # stable"
    ));
    assert!(ci.contains("toolchain: stable"));
    assert!(ci.contains("uses: actions/cache@55cc8345863c7cc4c66a329aec7e433d2d1c52a9 # v6.1.0"));
    assert!(!ci.contains("https://code.forgejo.org/actions/cache@v4"));
    assert!(
        ci.contains("uses: Swatinem/rust-cache@6323deb102c322ba6fcbdcafc7e3dddab59af2b6 # v2.9.2")
    );
    assert!(ci.contains("path: ~/.cargo/bin"));
    assert!(ci.contains("hashFiles('.github/workflows/*.yaml')"));
    assert!(ci.contains("cargo-bin-${{ runner.os }}-${{ runner.arch }}-"));
    assert!(ci.contains(
        "save-if: ${{ github.ref == format('refs/heads/{0}', github.event.repository.default_branch) }}"
    ));
    assert!(!ci.contains("hashFiles('.forgejo/workflows/ci.yaml', '.github/workflows/ci.yaml')"));
    assert_verified_cargo_tools(&ci);
    assert!(!ci.contains("&>/dev/null"));
    assert!(ci.contains("run: cargo-nextest nextest run --all-features"));
    assert!(ci.contains("run: cargo package --allow-dirty --list"));

    let publish = read(&temp.path().join(".github/workflows/publish-crate.yaml"));
    assert!(publish.contains("group: ${{ github.workflow_ref }}-${{ github.ref }}"));
    assert!(publish.contains("cancel-in-progress: false"));
    assert!(publish.contains("on:\n  push:\n    tags:\n      - \"[0-9]*\"\n"));
    assert!(!publish.contains("workflow_dispatch"));
    assert!(
        publish.contains("uses: actions/cache@55cc8345863c7cc4c66a329aec7e433d2d1c52a9 # v6.1.0")
    );
    assert!(!publish.contains("https://code.forgejo.org/actions/cache@v4"));
    assert!(
        publish.contains(
            "uses: Swatinem/rust-cache@6323deb102c322ba6fcbdcafc7e3dddab59af2b6 # v2.9.2"
        )
    );
    assert!(publish.contains("path: ~/.cargo/bin"));
    assert!(publish.contains("hashFiles('.github/workflows/*.yaml')"));
    assert!(publish.contains("cargo-bin-${{ runner.os }}-${{ runner.arch }}-"));
    assert!(publish.contains(
        "save-if: ${{ github.ref == format('refs/heads/{0}', github.event.repository.default_branch) }}"
    ));
    assert!(
        !publish.contains("hashFiles('.forgejo/workflows/ci.yaml', '.github/workflows/ci.yaml')")
    );
    assert_verified_cargo_tools(&publish);
    assert!(publish.contains("simit changelog release <version>"));
    assert!(publish.contains("run: cargo publish --dry-run"));
    assert!(
        publish.contains(r"cargo pkgid -p demo | awk -F'[#@]' 'NF > 1 {print $NF}' | tail -n 1")
    );
    assert!(!publish.contains("CARGO_REGISTRY_TOKEN"));
    assert!(!publish.contains("CRATES_IO_API_TOKEN"));
    let trusted = read(
        &temp
            .path()
            .join(".github/workflows/trusted-publish-crate.yaml"),
    );
    assert!(trusted.contains("workflow_run:"));
    assert!(trusted.contains("--publisher-stage publish"));
    assert!(!trusted.contains("simit-cargo-tools."));
    assert!(trusted.contains(
        "already-published crates with matching checksums exit 0 after exact registry resolution"
    ));
    assert!(!publish.contains("cargo login"));
    // Regression: the publish workflow must not infer the release version from
    // the first package in workspace-wide cargo metadata.
    assert!(
        !publish.contains("cargo metadata --no-deps --format-version 1"),
        "publish workflow must use a package-scoped version extractor"
    );
}

#[test]
fn github_ignores_forgejo_step_runner_labels() {
    let temp = init_package(true);
    fs::write(
        temp.path().join("simit.toml"),
        r#"[ci]
provider = "actions"
platform = "github"
runtime = "nix"
runner = "ubuntu-24.04"
step_runners = { nix-check = "atlas-nix-trusted", cargo-test = "codeberg-medium" }
"#,
    )
    .unwrap();

    let status = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args([
            "init",
            "ci",
            "--ci-provider",
            "actions",
            "--platform",
            "github",
        ])
        .status()
        .unwrap();
    assert!(status.success());

    let ci = read(&temp.path().join(".github/workflows/ci.yaml"));
    assert!(ci.contains("runs-on: ubuntu-24.04"));
    assert!(!ci.contains("atlas-nix-trusted"));
    assert!(!ci.contains("codeberg-medium"));
}

#[test]
fn generated_workflows_include_project_ci_setup_and_env() {
    let temp = init_package(true);
    write_ci_customization_config(temp.path());

    let status = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args([
            "init",
            "ci",
            "--platform",
            "forgejo",
            "--runtime",
            "nix",
            "--with-artifacts",
        ])
        .status()
        .unwrap();
    assert!(status.success());

    for path in [
        ".forgejo/workflows/ci.yaml",
        ".forgejo/workflows/publish-crate.yaml",
        ".forgejo/workflows/release-artifacts.yaml",
    ] {
        let workflow = read(&temp.path().join(path));
        assert_yaml_parses(&workflow);
        assert!(workflow.contains("# Project-required secrets:\n# - SKILLNET_TEST_PG_URL"));
        assert!(workflow.contains(
            "    env:\n      NIX_CONFIG: \"experimental-features = nix-command flakes\"\n      XDG_CACHE_HOME: \"/tmp/.cache\"\n      CARGO_HOME: \"/tmp/.cargo\"\n      SKILLNET_TEST_PG_URL: \"${{ secrets.SKILLNET_TEST_PG_URL }}\""
        ));
        assert!(workflow.contains("      - name: Validate required environment"));
        assert!(workflow.contains(
            "if [ -z \"${VSCE_PAT_FILE:-}\" ]; then echo 'VSCE_PAT_FILE is required by simit project configuration.' >&2; exit 1; fi"
        ));
        assert!(workflow.contains(
            "if [ ! -r \"${VSCE_PAT_FILE}\" ] || [ ! -s \"${VSCE_PAT_FILE}\" ]; then echo 'VSCE_PAT_FILE must point to a readable, non-empty file.' >&2; exit 1; fi"
        ));
        assert!(workflow.contains(
            "if [ -z \"${OVSX_PAT_FILE:-}\" ]; then echo 'OVSX_PAT_FILE is required by simit project configuration.' >&2; exit 1; fi"
        ));
        assert!(workflow.contains(
            "if [ ! -r \"${OVSX_PAT_FILE}\" ] || [ ! -s \"${OVSX_PAT_FILE}\" ]; then echo 'OVSX_PAT_FILE must point to a readable, non-empty file.' >&2; exit 1; fi"
        ));
        assert!(workflow.contains("      - name: Project setup\n        run: apt-get update && apt-get install -y --no-install-recommends postgresql-client"));
    }
}

#[test]
fn forgejo_auto_runtime_uses_rust_container_even_when_flake_exists() {
    let temp = init_package(true);

    let status = simit_with_user_config(temp.path())
        .env("HOME", temp.path())
        .current_dir(temp.path())
        .args([
            "init",
            "ci",
            "--platform",
            "forgejo",
            "--with-nextest",
            "--with-audit",
            "--with-deny",
            "--publish-crates",
        ])
        .status()
        .unwrap();
    assert!(status.success());

    let ci = read(&temp.path().join(".forgejo/workflows/ci.yaml"));
    assert_all_branch_push_trigger(&ci);
    assert!(ci.contains("runs-on: atlas"));
    assert!(ci.contains("cancel-in-progress: true"));
    assert!(ci.contains("container: rust:1.85-bookworm"));
    assert!(!ci.contains("SCCACHE_REDIS_ENDPOINT:"));
    assert!(!ci.contains("SCCACHE_REDIS_KEY_PREFIX:"));
    assert!(ci.contains("name: Verify compiler cache"));
    assert!(ci.contains("/usr/local/bin/sccache --zero-stats"));
    assert!(ci.contains("name: Record compiler cache stats"));
    assert!(ci.contains("uses: https://code.forgejo.org/actions/checkout@34e114876b0b11c390a56381ad16ebd13914f8d5 # v4.3.1"));
    assert!(ci.contains("uses: https://code.forgejo.org/actions/cache@0057852bfaa89a56745cba8c7296529d2fc39830 # v4.3.0"));
    assert!(!ci.contains("uses: https://github.com/Swatinem/rust-cache@v2"));
    assert!(ci.contains("path: ~/.cargo/bin"));
    assert!(ci.contains("hashFiles('.forgejo/workflows/*.yaml')"));
    assert!(!ci.contains("hashFiles('.forgejo/workflows/ci.yaml', '.github/workflows/ci.yaml')"));
    assert_verified_cargo_tools(&ci);
    assert!(!ci.contains("&>/dev/null"));
    assert!(!ci.contains("run: apk add --no-cache git build-base"));
    assert!(ci.contains("run: rustup component add clippy rustfmt"));
    assert!(ci.contains("run: cargo-nextest nextest run --all-features"));
    assert!(!ci.contains("uses: https://github.com/cachix/install-nix-action@v31"));

    let publish = read(&temp.path().join(".forgejo/workflows/publish-crate.yaml"));
    assert!(publish.contains("simit changelog release <version>"));
    assert!(publish.contains("runs-on: atlas"));
    assert!(publish.contains("container: rust:1.85-bookworm"));
    assert!(publish.contains("uses: https://code.forgejo.org/actions/cache@0057852bfaa89a56745cba8c7296529d2fc39830 # v4.3.0"));
    assert!(!publish.contains("uses: https://github.com/Swatinem/rust-cache@v2"));
    assert!(publish.contains("path: ~/.cargo/bin"));
    assert!(publish.contains("hashFiles('.forgejo/workflows/*.yaml')"));
    assert!(
        !publish.contains("hashFiles('.forgejo/workflows/ci.yaml', '.github/workflows/ci.yaml')")
    );
    assert_verified_cargo_tools(&publish);
    assert!(
        publish.contains(r"cargo pkgid -p demo | awk -F'[#@]' 'NF > 1 {print $NF}' | tail -n 1")
    );
}

#[test]
fn rendered_ci_yaml_parses_as_valid_yaml() {
    let temp = init_package(true);

    let status = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args([
            "init",
            "ci",
            "--platform",
            "forgejo",
            "--with-nextest",
            "--with-audit",
            "--with-deny",
        ])
        .status()
        .unwrap();
    assert!(status.success());

    let ci = read(&temp.path().join(".forgejo/workflows/ci.yaml"));
    assert_yaml_parses(&ci);
}

#[test]
fn forgejo_runner_override_applies_to_all_jobs() {
    let temp = init_package(true);

    let status = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args([
            "init",
            "ci",
            "--platform",
            "forgejo",
            "--runtime",
            "nix",
            "--runner",
            "codeberg-medium-lazy",
            "--publish-crates",
        ])
        .status()
        .unwrap();
    assert!(status.success());

    let ci = read(&temp.path().join(".forgejo/workflows/ci.yaml"));
    assert!(ci.contains("runs-on: codeberg-medium-lazy"));

    let publish = read(&temp.path().join(".forgejo/workflows/publish-crate.yaml"));
    assert!(publish.contains("runs-on: codeberg-medium-lazy"));
}

#[test]
fn forgejo_runner_override_does_not_require_user_config() {
    let temp = init_package(false);

    let status = simit()
        .current_dir(temp.path())
        .args([
            "init",
            "ci",
            "--platform",
            "forgejo",
            "--runner",
            "atlas",
            "--publish-crates",
        ])
        .status()
        .unwrap();
    assert!(status.success());

    let ci = read(&temp.path().join(".forgejo/workflows/ci.yaml"));
    assert!(ci.contains("runs-on: atlas"));

    let publish = read(&temp.path().join(".forgejo/workflows/publish-crate.yaml"));
    assert!(publish.contains("runs-on: atlas"));
}

#[test]
fn forgejo_user_config_can_render_structured_runner_labels() {
    let temp = init_package(false);

    let status = simit_with_multilabel_user_config(temp.path())
        .current_dir(temp.path())
        .args(["init", "ci", "--platform", "forgejo", "--publish-crates"])
        .status()
        .unwrap();
    assert!(status.success());

    let ci = read(&temp.path().join(".forgejo/workflows/ci.yaml"));
    assert!(ci.contains("runs-on: [\"self-hosted\", \"atlas\"]"));

    let publish = read(&temp.path().join(".forgejo/workflows/publish-crate.yaml"));
    assert!(publish.contains("runs-on: [\"self-hosted\", \"atlas\"]"));
}

#[test]
fn forgejo_nix_runtime_uses_nix_runner_for_publish_jobs() {
    let temp = init_package(true);

    let status = simit_with_split_runtime_user_config(temp.path())
        .current_dir(temp.path())
        .args([
            "init",
            "ci",
            "--platform",
            "forgejo",
            "--runtime",
            "nix",
            "--publish-crates",
        ])
        .status()
        .unwrap();
    assert!(status.success());

    let ci = read(&temp.path().join(".forgejo/workflows/ci.yaml"));
    assert!(ci.contains("runs-on: atlas-nix-trusted"));

    let publish = read(&temp.path().join(".forgejo/workflows/publish-crate.yaml"));
    assert!(publish.contains("runs-on: atlas-nix-trusted"));
}

#[test]
fn featureful_package_gets_no_default_feature_checks() {
    let temp = TempDir::new().unwrap();
    let root = temp.path();

    fs::write(
        root.join("Cargo.toml"),
        r#"[package]
name = "demo"
version = "0.1.0"
edition = "2024"
rust-version = "1.85"

[features]
default = ["sync"]
sync = []
"#,
    )
    .unwrap();
    fs::create_dir(root.join("src")).unwrap();
    fs::write(root.join("src/main.rs"), "fn main() {}\n").unwrap();

    let status = simit_with_user_config(root)
        .current_dir(root)
        .args(["init", "ci", "--platform", "forgejo"])
        .status()
        .unwrap();
    assert!(status.success());

    let ci = read(&root.join(".forgejo/workflows/ci.yaml"));
    assert!(ci.contains("run: cargo test --all-features"));
    assert!(ci.contains("run: cargo test --no-default-features"));
    assert!(ci.contains("run: cargo clippy --all-targets --all-features -- --deny warnings"));
    assert!(
        ci.contains("run: cargo clippy --all-targets --no-default-features -- --deny warnings")
    );
}

#[test]
fn self_check_preserves_runner_override() {
    let temp = TempDir::new().unwrap();
    let root = temp.path();

    fs::write(
        root.join("Cargo.toml"),
        r#"[package]
name = "simit"
version = "0.1.0"
edition = "2024"
rust-version = "1.85"
"#,
    )
    .unwrap();
    fs::create_dir(root.join("src")).unwrap();
    fs::write(root.join("src/main.rs"), "fn main() {}\n").unwrap();
    fs::write(root.join("flake.nix"), "{}\n").unwrap();

    let status = simit_with_user_config(root)
        .current_dir(root)
        .args([
            "init",
            "ci",
            "--platform",
            "forgejo",
            "--runner",
            "codeberg-medium",
        ])
        .status()
        .unwrap();
    assert!(status.success());

    let ci = read(&root.join(".forgejo/workflows/ci.yaml"));
    assert!(
        ci.contains("cargo run -- init ci --platform forgejo --runner codeberg-medium --check")
    );
}

#[test]
fn self_check_preserves_windows_packager_flags() {
    let temp = TempDir::new().unwrap();
    let root = temp.path();

    fs::write(
        root.join("Cargo.toml"),
        r#"[package]
name = "simit"
version = "0.1.0"
edition = "2024"
rust-version = "1.85"
authors = ["Example Maintainers"]
license = "MIT"
description = "demo binary"
homepage = "https://example.com/demo"
"#,
    )
    .unwrap();
    fs::create_dir(root.join("src")).unwrap();
    fs::write(root.join("src/main.rs"), "fn main() {}\n").unwrap();
    write_windows_packager_config(root);

    let status = simit_with_user_config(root)
        .current_dir(root)
        .args([
            "init",
            "ci",
            "--platform",
            "github",
            "--with-chocolatey",
            "--with-scoop",
            "--windows-runner",
            "windows-latest",
            "--publish-strategy",
            "members",
        ])
        .status()
        .unwrap();
    assert!(status.success());

    let ci = read(&root.join(".github/workflows/ci.yaml"));
    assert!(ci.contains(
        "cargo run -- init ci --platform github --runner ubuntu-latest --windows-runner windows-latest --with-artifacts --publish-crates --with-chocolatey --with-scoop --check"
    ));
}

#[test]
fn check_succeeds_when_workflows_are_current() {
    let temp = init_package(true);

    let write_status = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args(["init", "ci", "--platform", "forgejo", "--publish-crates"])
        .status()
        .unwrap();
    assert!(write_status.success());

    let check_status = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args(["init", "ci", "--platform", "forgejo", "--check"])
        .status()
        .unwrap();
    assert!(check_status.success());
}

#[test]
fn project_check_command_replaces_generic_cargo_lane() {
    let temp = init_package(true);
    fs::write(
        temp.path().join("simit.toml"),
        r#"[ci]
platform = "forgejo"
runtime = "nix"
runner = "atlas"
check_command = "cargo xtask ci"
nix_flake_check = false
"#,
    )
    .unwrap();

    let status = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args([
            "init",
            "ci",
            "--platform",
            "forgejo",
            "--runtime",
            "nix",
            "--runner",
            "atlas",
        ])
        .status()
        .unwrap();
    assert!(status.success());

    let ci = read(&temp.path().join(".forgejo/workflows/ci.yaml"));
    assert!(ci.contains("name: Project checks"));
    assert!(ci.contains("nix develop -c sh -c 'cargo xtask ci'"));
    assert!(!ci.contains("cargo fmt --all -- --check"));
    assert!(!ci.contains("cargo clippy"));
    assert!(!ci.contains("nix flake check"));
}

#[test]
fn project_check_command_keeps_nix_flake_check_by_default() {
    let temp = init_package(true);
    fs::write(
        temp.path().join("simit.toml"),
        r#"[ci]
platform = "github"
runtime = "nix"
runner = "ubuntu-latest"
check_command = "cargo xtask ci"
"#,
    )
    .unwrap();

    let status = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args([
            "init",
            "ci",
            "--platform",
            "github",
            "--runtime",
            "nix",
            "--runner",
            "ubuntu-latest",
        ])
        .status()
        .unwrap();
    assert!(status.success());

    let ci = read(&temp.path().join(".github/workflows/ci.yaml"));
    assert!(ci.contains("name: Check flake"));
    assert!(ci.contains("name: Project checks"));
}

#[test]
fn nix_cargo_cache_is_opt_in_for_nix_runtime() {
    let temp = init_package(true);
    fs::write(
        temp.path().join("simit.toml"),
        r#"[ci]
platform = "github"
runtime = "nix"
runner = "ubuntu-latest"
with_nix_cargo_cache = true
"#,
    )
    .unwrap();

    let status = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args(["init", "ci", "--platform", "github", "--runtime", "nix"])
        .status()
        .unwrap();
    assert!(status.success());

    let ci = read(&temp.path().join(".github/workflows/ci.yaml"));
    assert!(ci.contains("name: Cache Nix Cargo registry + target"));
    assert!(ci.contains("/tmp/.cargo/registry"));
    assert!(ci.contains("/tmp/.cargo/git"));
    assert!(ci.contains("target"));
    assert!(ci.contains(
        "hashFiles('Cargo.lock', 'flake.lock', 'flake.nix', 'rust-toolchain.toml', '.cargo/config', '.cargo/config.toml')"
    ));
    let disabled = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args(["init", "ci", "--with-nix-cargo-cache=false"])
        .output()
        .unwrap();
    assert!(
        disabled.status.success(),
        "{}",
        String::from_utf8_lossy(&disabled.stderr)
    );
    assert!(!read(&temp.path().join(".github/workflows/ci.yaml")).contains("Cache Nix Cargo"));
    let check = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args(["init", "ci", "--check"])
        .output()
        .unwrap();
    assert!(
        check.status.success(),
        "{}",
        String::from_utf8_lossy(&check.stderr)
    );
}

#[test]
fn invalid_nix_cargo_cache_requests_preserve_project_files() {
    for policy in [
        "runtime = \"cargo\"\n",
        "runtime = \"nix\"\nprovider = \"crow\"\nplatform = \"forgejo\"\n",
        "runtime = \"nix\"\n[ci.extra_env]\nCARGO_HOME = \"/custom\"\n",
        "runtime = \"nix\"\n[ci.extra_env]\nCARGO_TARGET_DIR = \"/custom\"\n",
    ] {
        let temp = init_package(true);
        let config = format!("[ci]\nwith_nix_cargo_cache = true\n{policy}");
        fs::write(temp.path().join("simit.toml"), &config).unwrap();
        let output = simit_with_user_config(temp.path())
            .current_dir(temp.path())
            .args(["init", "ci"])
            .output()
            .unwrap();
        assert!(!output.status.success(), "{policy}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("with_nix_cargo_cache"),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(read(&temp.path().join("simit.toml")), config);
        assert!(!temp.path().join(".github/workflows/ci.yaml").exists());
        assert!(!temp.path().join(".crow/build.yaml").exists());
    }
}

#[test]
fn project_check_and_flake_check_override_round_trip() {
    let temp = init_package(true);
    fs::write(temp.path().join("simit.toml"), "[ci]\nplatform = \"github\"\nruntime = \"nix\"\ncheck_command = \"cargo xtask ci\"\nnix_flake_check = false\n").unwrap();
    for (flag, enabled) in [
        ("--nix-flake-check=true", true),
        ("--nix-flake-check=false", false),
    ] {
        let output = simit_with_user_config(temp.path())
            .current_dir(temp.path())
            .args(["init", "ci", flag])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let ci = read(&temp.path().join(".github/workflows/ci.yaml"));
        assert_eq!(ci.contains("run: nix flake check"), enabled);
        assert!(ci.contains("Project checks"));
        let check = simit_with_user_config(temp.path())
            .current_dir(temp.path())
            .args(["init", "ci", "--check"])
            .output()
            .unwrap();
        assert!(
            check.status.success(),
            "{}",
            String::from_utf8_lossy(&check.stderr)
        );
    }
}

#[test]
fn project_check_commands_render_as_yaml_blocks() {
    let temp = init_package(true);
    fs::write(
        temp.path().join("simit.toml"),
        r#"[ci]
platform = "github"
runtime = "nix"
runner = "ubuntu-latest"
check_command = "printf 'url: # safe' && cargo xtask ci"
"#,
    )
    .unwrap();

    let status = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args(["init", "ci", "--platform", "github", "--runtime", "nix"])
        .status()
        .unwrap();
    assert!(status.success());
    let ci = read(&temp.path().join(".github/workflows/ci.yaml"));
    assert!(ci.contains("run: |\n          nix develop -c sh -c 'printf"));
    assert!(ci.contains(" && cargo xtask ci'"));
    assert_yaml_parses(&ci);
}

#[test]
fn granular_project_check_commands_render_as_yaml_blocks() {
    let temp = init_package(true);
    fs::write(
        temp.path().join("simit.toml"),
        r#"[ci]
platform = "forgejo"
runtime = "nix"
runner = "atlas"
check_command = "printf 'url: # safe' && cargo xtask ci"
"#,
    )
    .unwrap();

    let status = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args([
            "init",
            "ci",
            "--platform",
            "forgejo",
            "--runtime",
            "nix",
            "--runner",
            "atlas",
            "--granular",
        ])
        .status()
        .unwrap();
    assert!(status.success());

    let ci = read(&temp.path().join(".forgejo/workflows/ci.yaml"));
    assert!(ci.contains("run: |\n          nix develop -c sh -c 'printf"));
    assert!(ci.contains(" && cargo xtask ci'"));
    assert_yaml_parses(&ci);
}

#[test]
fn crow_cargo_steps_install_rust_components_before_use() {
    let temp = init_package(true);
    fs::write(
        temp.path().join("simit.toml"),
        r#"[ci]
provider = "crow"
platform = "forgejo"
runtime = "cargo"
runner = "atlas"
check_command = "cargo xtask ci"
"#,
    )
    .unwrap();

    let status = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args([
            "init",
            "ci",
            "--platform",
            "forgejo",
            "--runtime",
            "cargo",
            "--runner",
            "atlas",
        ])
        .status()
        .unwrap();
    assert!(status.success());

    let ci = read(&temp.path().join(".crow/build.yaml"));
    let (_, command) = ci.split_once("$$(rustup default)").unwrap();
    let (_, command) = command
        .split_once("cargo clippy --version >/dev/null 2>&1 || rustup component add clippy")
        .unwrap();
    let (_, command) = command
        .split_once("rustfmt --version >/dev/null 2>&1 || rustup component add rustfmt")
        .unwrap();
    assert!(command.contains("cargo xtask ci"));
}

#[test]
fn crow_ci_check_ignores_release_workflow_owned_by_init_release() {
    let temp = init_package(true);
    fs::write(
        temp.path().join("simit.toml"),
        r#"[ci]
provider = "crow"
platform = "forgejo"
runtime = "nix"
runner = "atlas"
"#,
    )
    .unwrap();

    let write_status = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args([
            "init",
            "ci",
            "--platform",
            "forgejo",
            "--runtime",
            "nix",
            "--runner",
            "atlas",
        ])
        .status()
        .unwrap();
    assert!(write_status.success());
    fs::write(
        temp.path().join(".crow/release.yaml"),
        "# Generated by simit. Manual edits will be reported as ci=drift.\n",
    )
    .unwrap();

    let check_status = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args([
            "init",
            "ci",
            "--platform",
            "forgejo",
            "--runtime",
            "nix",
            "--runner",
            "atlas",
            "--check",
        ])
        .status()
        .unwrap();
    assert!(check_status.success());
}

#[test]
fn workspace_flag_generates_per_package_workflows() {
    let temp = init_workspace_fixture();

    let status = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args([
            "init",
            "ci",
            "--platform",
            "forgejo",
            "--workspace",
            "--publish-crates",
        ])
        .status()
        .unwrap();
    assert!(status.success());

    assert!(!temp.path().join(".forgejo/workflows/ci.yaml").exists());
    assert!(
        !temp
            .path()
            .join(".forgejo/workflows/publish-crate.yaml")
            .exists()
    );

    let alpha_ci = read(&temp.path().join(".forgejo/workflows/ci-alpha.yaml"));
    assert_yaml_parses(&alpha_ci);
    assert!(alpha_ci.contains("container: rust:1.85-bookworm"));
    assert!(alpha_ci.contains("run: cargo test -p alpha --all-features"));
    assert!(
        alpha_ci
            .contains("run: cargo clippy -p alpha --all-targets --all-features -- --deny warnings")
    );
    assert!(alpha_ci.contains("run: cargo package -p alpha --allow-dirty --list"));
    assert!(!alpha_ci.contains("--no-default-features"));

    let beta_ci = read(&temp.path().join(".forgejo/workflows/ci-beta.yaml"));
    assert_yaml_parses(&beta_ci);
    assert!(beta_ci.contains("run: cargo test -p beta --all-features"));
    assert!(beta_ci.contains("run: cargo test -p beta --no-default-features"));
    assert!(beta_ci.contains(
        "run: cargo clippy -p beta --all-targets --no-default-features -- --deny warnings"
    ));
    assert!(beta_ci.contains("run: cargo package -p beta --allow-dirty --list"));

    let alpha_publish = read(
        &temp
            .path()
            .join(".forgejo/workflows/publish-crate-alpha.yaml"),
    );
    assert_yaml_parses(&alpha_publish);
    assert!(alpha_publish.contains("run: cargo publish -p alpha --dry-run"));
    assert!(alpha_publish.contains("cargo publish -p alpha"));

    let beta_publish = read(
        &temp
            .path()
            .join(".forgejo/workflows/publish-crate-beta.yaml"),
    );
    assert_yaml_parses(&beta_publish);
    assert!(beta_publish.contains("run: cargo publish -p beta --dry-run"));
    assert!(beta_publish.contains("cargo publish -p beta"));
}

#[test]
fn github_workspace_workflows_have_path_scoped_concurrency() {
    let temp = init_workspace_fixture();
    let status = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args(["init", "ci", "--platform", "github", "--workspace"])
        .status()
        .unwrap();
    assert!(status.success());

    for member in ["alpha", "beta"] {
        let workflow = read(
            &temp
                .path()
                .join(format!(".github/workflows/ci-{member}.yaml")),
        );
        let yaml: serde_yaml::Value = serde_yaml::from_str(&workflow).unwrap();
        let expected_name = format!("CI ({member})");
        assert_eq!(yaml["name"].as_str(), Some(expected_name.as_str()));
        let group = yaml["concurrency"]["group"].as_str().unwrap();
        // Workflow identity must still isolate source paths and event types.
        assert!(group.contains("${{ github.workflow_ref }}"), "{group}");
        assert!(group.contains("${{ github.event_name }}"), "{group}");
        assert!(
            group.contains("github.head_ref || github.ref_name"),
            "{group}"
        );
        assert_eq!(
            yaml["concurrency"]["cancel-in-progress"].as_bool(),
            Some(true)
        );
    }
}

#[test]
fn aggregate_workspace_strategy_generates_one_workspace_workflow() {
    let temp = init_workspace_fixture();
    fs::write(temp.path().join("flake.nix"), "{ outputs = _: {}; }\n").unwrap();

    let status = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args([
            "init",
            "ci",
            "--platform",
            "github",
            "--runtime",
            "nix",
            "--workspace",
            "--workspace-strategy",
            "aggregate",
        ])
        .status()
        .unwrap();
    assert!(status.success());

    let workflow = temp.path().join(".github/workflows/ci.yaml");
    assert!(workflow.exists());
    assert!(!temp.path().join(".github/workflows/ci-alpha.yaml").exists());
    assert!(!temp.path().join(".github/workflows/ci-beta.yaml").exists());

    let ci = read(&workflow);
    assert_yaml_parses(&ci);
    assert!(ci.contains("run: nix develop -c cargo test --workspace --all-features"));
    assert!(ci.contains(
        "run: nix develop -c cargo clippy --workspace --all-targets --all-features -- --deny warnings"
    ));
    assert!(!ci.contains("cargo package"));
}

#[test]
fn actions_aggregate_ignores_excluded_packages_for_image_and_feature_passes() {
    let temp = init_workspace_fixture();
    let root = temp.path();
    let beta = root.join("crates/beta/Cargo.toml");
    fs::write(&beta, read(&beta).replace("1.85", "1.93")).unwrap();
    for (excluded, image, no_default) in [
        ("alpha", "rust:1.93-trixie", true),
        ("beta", "rust:1.85-bookworm", false),
    ] {
        fs::write(root.join("simit.toml"), format!("[ci]\nplatform = 'forgejo'\nruntime = 'cargo'\nworkspace = true\nworkspace_strategy = 'aggregate'\nexclude_packages = ['{excluded}']\n")).unwrap();
        let run = |args: &[&str]| {
            simit_with_user_config(root)
                .current_dir(root)
                .args(args)
                .output()
                .unwrap()
        };
        let output = run(&["init", "ci"]);
        assert!(output.status.success(), "{output:?}");
        let ci = read(&root.join(".forgejo/workflows/ci.yaml"));
        assert!(ci.contains(image), "{ci}");
        assert_eq!(ci.contains("--no-default-features"), no_default, "{ci}");
        let audit = run(&["projects", "audit", "--json", "."]);
        assert!(audit.status.success(), "{audit:?}");
        let audit: serde_json::Value = serde_json::from_slice(&audit.stdout).unwrap();
        assert_eq!(audit["projects"][0]["ciStatus"], "managed", "{audit}");
    }
}

#[test]
fn aggregate_workspace_ci_can_retain_independent_original_events() {
    for separate_events in [false, true] {
        let temp = init_workspace_fixture();
        let setting = if separate_events {
            "separate_events = true\n"
        } else {
            ""
        };
        fs::write(
            temp.path().join("simit.toml"),
            format!("[ci]\nworkspace = true\nworkspace_strategy = \"aggregate\"\n{setting}"),
        )
        .unwrap();
        let generate = || {
            simit_with_user_config(temp.path())
                .current_dir(temp.path())
                .args(["init", "ci", "--platform", "github", "--runtime", "cargo"])
                .output()
                .unwrap()
        };
        let result = generate();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        let workflow = read(&temp.path().join(".github/workflows/ci.yaml"));
        let yaml: serde_yaml::Value = serde_yaml::from_str(&workflow).unwrap();
        let group = yaml["concurrency"]["group"].as_str().unwrap();
        let resolve = |event: &str, source_repository: &str, branch: &str| {
            let event_ref = if event == "pull_request" {
                "refs/pull/9/merge".to_owned()
            } else {
                format!("refs/heads/{branch}")
            };
            let resolved = group
                .replace(
                    "${{ github.workflow_ref }}",
                    &format!("owner/project/.github/workflows/ci.yaml@{event_ref}"),
                )
                .replace("${{ github.event_name }}", event)
                .replace(
                    "${{ github.event.pull_request.head.repo.full_name || github.repository }}",
                    source_repository,
                )
                .replace(
                    "${{ github.event.pull_request.head.ref || github.ref_name }}",
                    branch,
                )
                .replace(
                    "${{ github.ref_type == 'tag' && github.ref || format('refs/heads/{0}', github.event.pull_request.head.ref || github.ref_name) }}",
                    &format!("refs/heads/{branch}"),
                );
            assert!(!resolved.contains("${{"), "unrecognized group: {resolved}");
            resolved
        };
        let push = resolve("push", "owner/project", "feature");
        let pr = resolve("pull_request", "owner/project", "feature");
        assert_ne!(push, pr);
        assert_ne!(pr, resolve("pull_request", "alice/project", "feature"));
        assert_ne!(pr, resolve("pull_request", "bob/project", "feature"));
        assert_ne!(push, resolve("push", "owner/project", "other-feature"));
        assert_eq!(push, resolve("push", "owner/project", "feature"));
        assert_eq!(yaml["concurrency"]["cancel-in-progress"], true);
        assert!(workflow.contains("cargo test --workspace --all-features"));

        // Regeneration must preserve the explicit producer policy and remain managed.
        assert!(generate().status.success());
        let config = simit::config::ProjectConfig::load(temp.path()).unwrap();
        assert_eq!(
            read(&temp.path().join("simit.toml")).contains("separate_events = true"),
            separate_events
        );
        assert_eq!(
            config.ci.workspace_strategy,
            simit::cli::WorkspaceStrategy::Aggregate
        );
        let check = simit_with_user_config(temp.path())
            .current_dir(temp.path())
            .args(["init", "ci", "--platform", "github", "--check", "--diff"])
            .output()
            .unwrap();
        assert!(
            check.status.success(),
            "{}",
            String::from_utf8_lossy(&check.stderr)
        );
    }
}

#[test]
fn aggregate_separate_events_preserve_completion_custody() {
    let temp = init_workspace_fixture();
    fs::write(
        temp.path().join("simit.toml"),
        r#"[ci]
platform = "github"
provider = "actions"
runtime = "cargo"
workspace = true
workspace_strategy = "aggregate"
separate_events = true
[ci.custody]
repository = "owner/project"
producer_attempt = 1
status_context = "simit/producer-custody"
[ci.custody.producers.CI]
workflow = ".github/workflows/ci.yaml"
jobs = ["test"]
"#,
    )
    .unwrap();
    let generate = || {
        simit_with_user_config(temp.path())
            .current_dir(temp.path())
            .args(["init", "ci"])
            .output()
            .unwrap()
    };
    let result = generate();
    assert!(result.status.success(), "{result:?}");
    let config_path = temp.path().join("simit.toml");
    let config = simit::config::ProjectConfig::load(temp.path()).unwrap();
    let observer_path = temp.path().join(".github/workflows/producer-custody.yaml");
    let observer = read(&observer_path);
    assert!(config.ci.separate_events);
    assert_eq!(
        observer,
        simit::render::ci::custody::file(config.ci.custody.as_ref().unwrap())
            .unwrap()
            .content
    );
    assert!(
        read(&temp.path().join(".github/workflows/ci.yaml")).contains("${{ github.event_name }}")
    );
    let persisted_config = read(&config_path);
    assert!(generate().status.success());
    assert_eq!(read(&config_path), persisted_config);
    assert_eq!(read(&observer_path), observer);
    for args in [
        vec!["init", "ci", "--primary-only", "--check", "--diff"],
        vec!["init", "ci", "--primary-only"],
        vec!["init", "ci", "--primary-only", "--check", "--diff"],
    ] {
        let result = simit_with_user_config(temp.path())
            .current_dir(temp.path())
            .args(args)
            .output()
            .unwrap();
        assert!(result.status.success(), "{result:?}");
        assert_eq!(read(&config_path), persisted_config);
        assert_eq!(read(&observer_path), observer);
        assert!(
            read(&temp.path().join(".github/workflows/ci.yaml"))
                .contains("${{ github.event_name }}")
        );
    }
    assert!(
        simit_with_user_config(temp.path())
            .current_dir(temp.path())
            .args(["init", "ci", "--check", "--diff"])
            .status()
            .unwrap()
            .success()
    );
    assert_eq!(
        simit::registry::audit_ci(temp.path()).unwrap().status,
        simit::registry::FeatureStatus::Managed
    );
}

#[test]
fn separate_rust_ci_events_reject_unsupported_backends_without_effects() {
    for (platform, provider, workflow_path) in [
        ("forgejo", "actions", ".forgejo/workflows/ci.yaml"),
        ("forgejo", "crow", ".crow/build.yaml"),
    ] {
        let temp = init_package(false);
        fs::write(
            temp.path().join("simit.toml"),
            format!("[ci]\nplatform = '{platform}'\nprovider = '{provider}'\nruntime = 'cargo'\n"),
        )
        .unwrap();
        let generate = || {
            simit_with_user_config(temp.path())
                .current_dir(temp.path())
                .args(["init", "ci"])
                .output()
                .unwrap()
        };
        assert!(generate().status.success());
        let workflow = read(&temp.path().join(workflow_path));
        let config = read(&temp.path().join("simit.toml")).replacen(
            "[ci]\n",
            "[ci]\nseparate_events = true\n",
            1,
        );
        fs::write(temp.path().join("simit.toml"), &config).unwrap();
        let result = generate();
        assert!(!result.status.success());
        assert!(String::from_utf8_lossy(&result.stderr).contains("separate_events"));
        assert_eq!(read(&temp.path().join("simit.toml")), config);
        assert_eq!(read(&temp.path().join(workflow_path)), workflow);
        let error = simit::registry::audit_ci(temp.path()).unwrap_err();
        assert!(format!("{error:#}").contains("separate_events"));
    }
}

#[test]
fn separate_rust_ci_events_reject_non_rust_projects_without_effects() {
    for python in [false, true] {
        let temp = TempDir::new().unwrap();
        fs::write(temp.path().join("flake.nix"), "{ outputs = _: {}; }\n").unwrap();
        if python {
            fs::write(
                temp.path().join("pyproject.toml"),
                "[project]\nname = 'demo'\nversion = '0.1.0'\nrequires-python = '>=3.12'\n",
            )
            .unwrap();
            fs::write(temp.path().join("uv.lock"), "version = 1\n").unwrap();
        }
        fs::write(
            temp.path().join("simit.toml"),
            "[ci]\nplatform = 'github'\nprovider = 'actions'\nruntime = 'nix'\n",
        )
        .unwrap();
        let generate = || {
            simit_with_user_config(temp.path())
                .current_dir(temp.path())
                .args(["init", "ci"])
                .output()
                .unwrap()
        };
        assert!(generate().status.success());
        let workflow = read(&temp.path().join(".github/workflows/ci.yaml"));
        let config = read(&temp.path().join("simit.toml")).replacen(
            "[ci]\n",
            "[ci]\nseparate_events = true\n",
            1,
        );
        fs::write(temp.path().join("simit.toml"), &config).unwrap();
        let result = generate();
        assert!(!result.status.success());
        assert!(String::from_utf8_lossy(&result.stderr).contains("separate_events"));
        assert_eq!(read(&temp.path().join("simit.toml")), config);
        assert_eq!(
            read(&temp.path().join(".github/workflows/ci.yaml")),
            workflow
        );
        let error = simit::registry::audit_ci(temp.path()).unwrap_err();
        assert!(format!("{error:#}").contains("separate_events"));
    }
}

#[test]
fn aggregate_workspace_strategy_can_skip_all_feature_checks() {
    let temp = init_workspace_fixture();
    fs::write(temp.path().join("flake.nix"), "{ outputs = _: {}; }\n").unwrap();
    fs::write(
        temp.path().join("simit.toml"),
        "[ci]\nall_features = false\n",
    )
    .unwrap();

    let status = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args([
            "init",
            "ci",
            "--platform",
            "github",
            "--runtime",
            "nix",
            "--workspace",
            "--workspace-strategy",
            "aggregate",
        ])
        .status()
        .unwrap();
    assert!(status.success());

    let ci = read(&temp.path().join(".github/workflows/ci.yaml"));
    assert!(ci.contains("run: nix develop -c cargo test --workspace\n"));
    assert!(
        ci.contains(
            "run: nix develop -c cargo clippy --workspace --all-targets -- --deny warnings"
        )
    );
    assert!(!ci.contains("--all-features"));
}

#[test]
fn aggregate_workspace_strategy_can_limit_tests_to_library_targets() {
    let temp = init_workspace_fixture();
    fs::write(temp.path().join("flake.nix"), "{ outputs = _: {}; }\n").unwrap();
    fs::write(
        temp.path().join("simit.toml"),
        "[ci]\nunit_tests_only = true\n",
    )
    .unwrap();

    let status = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args([
            "init",
            "ci",
            "--platform",
            "github",
            "--runtime",
            "nix",
            "--workspace",
            "--workspace-strategy",
            "aggregate",
        ])
        .status()
        .unwrap();
    assert!(status.success());

    let ci = read(&temp.path().join(".github/workflows/ci.yaml"));
    assert!(
        ci.contains("run: nix develop -c cargo test --workspace --lib"),
        "generated CI:\n{ci}"
    );
}

#[test]
fn aggregate_unit_tests_only_repeat_target_groups_with_distinct_features() {
    for (provider, platform, path) in [
        ("crow", "forgejo", ".crow/build.yaml"),
        ("actions", "github", ".github/workflows/ci.yaml"),
    ] {
        let temp = init_workspace_fixture();
        let root = temp.path();
        let alpha = root.join("crates/alpha/Cargo.toml");
        let alpha_manifest = read(&alpha);
        let beta = root.join("crates/beta/Cargo.toml");
        let manifest = read(&beta);
        let beta_manifest = manifest.split("[features]").next().unwrap();
        fs::remove_file(root.join("crates/beta/src/lib.rs")).unwrap();
        fs::write(root.join("crates/beta/src/main.rs"), "fn main() {}\n").unwrap();
        let optional = "\n[features]\nopt = []\n";
        let default = "\n[features]\ndefault = ['opt']\nopt = []\n";
        for (all_features, lib_features, bin_features, lib_repeats, bin_repeats) in [
            (true, optional, "", true, false),
            (false, default, optional, true, false),
            (false, optional, default, false, true),
        ] {
            fs::write(&alpha, format!("{alpha_manifest}{lib_features}")).unwrap();
            fs::write(&beta, format!("{beta_manifest}{bin_features}")).unwrap();
            fs::write(
                root.join("simit.toml"),
                format!("[ci]\nprovider = '{provider}'\nplatform = '{platform}'\nruntime = 'cargo'\nworkspace = true\nworkspace_strategy = 'aggregate'\nunit_tests_only = true\nall_features = {all_features}\n"),
            ).unwrap();
            let output = simit()
                .current_dir(root)
                .args(["init", "ci"])
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            let workflow = read(&root.join(path));
            for (target, repeats) in [(" --lib", lib_repeats), (" --bins", bin_repeats)] {
                let passes: Vec<_> = workflow
                    .lines()
                    .filter(|line| line.contains("cargo test ") && line.contains(target))
                    .map(|line| line.contains("--no-default-features"))
                    .collect();
                let expected: &[bool] = if repeats { &[false, true] } else { &[false] };
                assert_eq!(passes, expected, "{provider}, {all_features}, {target}");
            }
        }
    }
}

#[test]
fn actions_cargo_runtime_survives_removing_workflows_on_a_flake_repo() {
    let temp = init_package(true);
    let root = temp.path();
    fs::write(
        root.join("flake.nix"),
        "{ outputs = _: { checks = {}; }; }\n",
    )
    .unwrap();
    let run = |args: &[&str]| {
        let output = simit()
            .current_dir(root)
            .args(["init", "ci", "--platform", "github"])
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    };
    run(&["--runtime", "cargo"]);
    let config: toml_edit::DocumentMut = read(&root.join("simit.toml")).parse().unwrap();
    assert_eq!(
        config["ci"].get("runtime").and_then(|item| item.as_str()),
        Some("cargo")
    );
    fs::remove_dir_all(root.join(".github/workflows")).unwrap();
    run(&[]);
    assert!(read(&root.join(".github/workflows/ci.yaml")).contains("run: cargo test"));
}

#[test]
fn workspace_publish_false_package_keeps_ci_but_skips_package_and_publish_workflows() {
    let temp = init_workspace_fixture();
    let beta_manifest = temp.path().join("crates/beta/Cargo.toml");
    let mut beta = fs::read_to_string(&beta_manifest).unwrap();
    beta = beta.replacen(
        "license = \"MIT\"\n",
        "license = \"MIT\"\npublish = false\n",
        1,
    );
    fs::write(&beta_manifest, beta).unwrap();

    let status = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args([
            "init",
            "ci",
            "--platform",
            "forgejo",
            "--workspace",
            "--publish-crates",
        ])
        .status()
        .unwrap();
    assert!(status.success());

    let beta_ci = read(&temp.path().join(".forgejo/workflows/ci-beta.yaml"));
    assert_yaml_parses(&beta_ci);
    assert!(beta_ci.contains("run: cargo test -p beta --all-features"));
    assert!(
        beta_ci
            .contains("run: cargo clippy -p beta --all-targets --all-features -- --deny warnings")
    );
    assert!(!beta_ci.contains("cargo package -p beta"));
    assert!(
        !temp
            .path()
            .join(".forgejo/workflows/publish-crate-beta.yaml")
            .exists()
    );

    let alpha_ci = read(&temp.path().join(".forgejo/workflows/ci-alpha.yaml"));
    assert!(alpha_ci.contains("run: cargo package -p alpha --allow-dirty --list"));
    assert!(
        temp.path()
            .join(".forgejo/workflows/publish-crate-alpha.yaml")
            .exists()
    );
}

#[test]
fn workspace_publish_tag_validation_is_package_scoped_for_diverging_versions() {
    let temp = init_diverging_workspace_fixture();

    let status = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args([
            "init",
            "ci",
            "--platform",
            "forgejo",
            "--workspace",
            "--publish-crates",
        ])
        .status()
        .unwrap();
    assert!(status.success());

    for (member, other) in [("member-a", "member-b"), ("member-b", "member-a")] {
        let workflow = read(
            &temp
                .path()
                .join(format!(".forgejo/workflows/publish-crate-{member}.yaml")),
        );
        assert_yaml_parses(&workflow);
        assert!(workflow.contains(&format!(
            r"cargo pkgid -p {member} | awk -F'[#@]' 'NF > 1 {{print $NF}}' | tail -n 1"
        )));
        assert!(!workflow.contains(&format!("cargo pkgid -p {other}")));
        assert!(!workflow.contains("cargo metadata --no-deps --format-version 1"));
    }
}

#[test]
fn package_flag_generates_selected_package_workflows() {
    let temp = init_workspace_fixture();

    let status = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args([
            "init",
            "ci",
            "--platform",
            "forgejo",
            "--package",
            "beta",
            "--publish-crates",
        ])
        .status()
        .unwrap();
    assert!(status.success());

    assert!(!temp.path().join(".forgejo/workflows/ci.yaml").exists());
    assert!(
        !temp
            .path()
            .join(".forgejo/workflows/ci-alpha.yaml")
            .exists()
    );
    assert!(temp.path().join(".forgejo/workflows/ci-beta.yaml").exists());

    let ci = read(&temp.path().join(".forgejo/workflows/ci-beta.yaml"));
    assert_yaml_parses(&ci);
    assert!(ci.contains("run: cargo test -p beta --all-features"));

    let publish = read(
        &temp
            .path()
            .join(".forgejo/workflows/publish-crate-beta.yaml"),
    );
    assert_yaml_parses(&publish);
    assert!(publish.contains("run: cargo publish -p beta --dry-run"));
}

#[test]
fn workspace_check_diff_detects_stale_generated_workflow() {
    let temp = init_workspace_fixture();

    let write_status = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args(["init", "ci", "--platform", "forgejo", "--workspace"])
        .status()
        .unwrap();
    assert!(write_status.success());

    fs::write(
        temp.path().join(".forgejo/workflows/ci-alpha.yaml"),
        "name: stale\n",
    )
    .unwrap();

    let output = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args([
            "init",
            "ci",
            "--platform",
            "forgejo",
            "--workspace",
            "--check",
            "--diff",
        ])
        .output()
        .unwrap();

    assert!(!output.status.success());
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains(".forgejo/workflows/ci-alpha.yaml differs"));
    assert!(stderr.contains("--- .forgejo/workflows/ci-alpha.yaml"));
}

#[test]
fn workspace_check_rejects_extra_managed_workflows() {
    let temp = init_workspace_fixture();

    let write_status = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args(["init", "ci", "--platform", "forgejo", "--workspace"])
        .status()
        .unwrap();
    assert!(write_status.success());

    for name in ["ci-old.yaml", "nix-builds.yaml", "prebuild.yaml"] {
        fs::write(
            temp.path().join(".forgejo/workflows").join(name),
            format!(
                "{}\nname: old\n",
                simit::render::ci::GENERATED_WORKFLOW_MARKER
            ),
        )
        .unwrap();
    }

    let output = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args([
            "init",
            "ci",
            "--platform",
            "forgejo",
            "--workspace",
            "--check",
        ])
        .output()
        .unwrap();

    assert!(!output.status.success());
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains(".forgejo/workflows/nix-builds.yaml is extra"));
    assert!(stderr.contains(".forgejo/workflows/ci-old.yaml is extra"));
    assert!(stderr.contains(".forgejo/workflows/prebuild.yaml is extra"));
}

#[test]
fn workspace_check_ignores_generated_release_workflow() {
    let temp = init_workspace_fixture();

    let write_status = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args(["init", "ci", "--platform", "forgejo", "--workspace"])
        .status()
        .unwrap();
    assert!(write_status.success());

    fs::write(
        temp.path().join(".forgejo/workflows/release.yml"),
        format!(
            "{}\nname: release\n",
            simit::render::ci::GENERATED_WORKFLOW_MARKER
        ),
    )
    .unwrap();

    let output = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args([
            "init",
            "ci",
            "--platform",
            "forgejo",
            "--workspace",
            "--check",
        ])
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn init_ci_blocks_without_exportable_maintainer_key() {
    let temp = init_package(false);
    let isolated_home = TempDir::new().unwrap();
    write_user_runner_config(isolated_home.path());

    let output = Command::new(env!("CARGO_BIN_EXE_simit"))
        .current_dir(temp.path())
        .env_remove("SIMIT_MAINTAINERS_GPG")
        .env("HOME", isolated_home.path())
        .env("XDG_CONFIG_HOME", isolated_home.path().join(".xdg"))
        .env("XDG_DATA_HOME", common::data_home_path())
        .env("GIT_CONFIG_GLOBAL", isolated_home.path().join("gitconfig"))
        .env("GIT_CONFIG_NOSYSTEM", "true")
        .args(["init", "ci", "--platform", "forgejo", "--publish-crates"])
        .output()
        .unwrap();

    assert!(!output.status.success());
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("release signing key not configured"));
    assert!(stderr.contains("git config user.signingkey"));
}

#[test]
fn release_trust_init_writes_maintainer_key() {
    let temp = init_package(false);

    let status = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args(["release", "trust", "init"])
        .status()
        .unwrap();

    assert!(status.success());
    assert_maintainer_key_written(temp.path());
}

#[test]
fn release_trust_check_accepts_existing_trust_root_without_local_key() {
    let temp = init_package(false);

    let init_status = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args(["release", "trust", "init"])
        .status()
        .unwrap();
    assert!(init_status.success());

    let isolated_home = TempDir::new().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_simit"))
        .current_dir(temp.path())
        .env_remove("SIMIT_MAINTAINERS_GPG")
        .env("HOME", isolated_home.path())
        .env("XDG_CONFIG_HOME", isolated_home.path().join("xdg"))
        .env("XDG_DATA_HOME", common::data_home_path())
        .env("GIT_CONFIG_GLOBAL", isolated_home.path().join("gitconfig"))
        .env("GIT_CONFIG_NOSYSTEM", "true")
        .args(["release", "trust", "check"])
        .output()
        .unwrap();

    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains("keys/maintainers.gpg is present and parseable"));
}

#[test]
fn check_fails_when_workflows_differ() {
    let temp = init_package(true);

    let write_status = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args(["init", "ci", "--platform", "forgejo", "--publish-crates"])
        .status()
        .unwrap();
    assert!(write_status.success());

    fs::write(
        temp.path().join(".forgejo/workflows/ci.yaml"),
        "name: stale\n",
    )
    .unwrap();

    let output = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args([
            "init",
            "ci",
            "--platform",
            "forgejo",
            "--publish-crates",
            "--check",
        ])
        .output()
        .unwrap();

    assert!(!output.status.success());
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("CI workflows are not up to date"));
    assert!(
        stderr.contains("run `simit init ci --platform forgejo --ci-provider actions`"),
        "stderr:\n{stderr}"
    );
    assert!(stderr.contains(".forgejo/workflows/ci.yaml differs"));
}

#[test]
fn check_failure_hint_includes_transient_generation_flags() {
    let temp = init_workspace_fixture();
    fs::write(temp.path().join("flake.nix"), "{}\n").unwrap();

    let write_status = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args([
            "init",
            "ci",
            "--platform",
            "forgejo",
            "--runtime",
            "nix",
            "--runner",
            "atlas",
            "--workspace",
            "--with-deny",
            "--with-artifacts",
        ])
        .status()
        .unwrap();
    assert!(write_status.success());

    fs::write(
        temp.path().join(".forgejo/workflows/ci-alpha.yaml"),
        "name: stale\n",
    )
    .unwrap();

    let output = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args([
            "init",
            "ci",
            "--platform",
            "forgejo",
            "--runtime",
            "nix",
            "--runner",
            "atlas-nix-trusted",
            "--workspace",
            "--with-deny",
            "--with-artifacts",
            "--check",
        ])
        .output()
        .unwrap();

    assert!(!output.status.success());
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        stderr.contains(
            "run `simit init ci --platform forgejo --ci-provider actions --runtime nix --runner atlas-nix-trusted"
        ),
        "stderr:\n{stderr}"
    );
    assert!(stderr.contains("--workspace --with-deny --with-artifacts"));
    assert!(stderr.contains(".forgejo/workflows/ci-alpha.yaml differs"));
    let hint = stderr.split('`').nth(1).unwrap();
    assert!(
        simit_with_user_config(temp.path())
            .current_dir(temp.path())
            .args(hint.split_whitespace().skip(1))
            .status()
            .unwrap()
            .success()
    );
    assert!(
        simit_with_user_config(temp.path())
            .current_dir(temp.path())
            .args(["init", "ci", "--check"])
            .status()
            .unwrap()
            .success()
    );
}

#[test]
fn init_ci_persists_resolved_options_in_simit_toml() {
    let temp = init_package(true);

    let status = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args([
            "init",
            "ci",
            "--platform",
            "forgejo",
            "--runtime",
            "nix",
            "--with-audit",
            "--with-deny",
            "--with-docs",
            "--with-msrv",
        ])
        .status()
        .unwrap();
    assert!(status.success());

    let config = read(&temp.path().join("simit.toml"));
    assert!(config.contains("[ci]"));
    assert!(config.contains("runtime = \"nix\""));
    assert!(config.contains("runner = \"atlas\""));
    assert!(config.contains("with_audit = true"));
    assert!(config.contains("with_deny = true"));
    assert!(config.contains("with_docs = true"));
    assert!(config.contains("with_msrv = true"));
}

#[test]
fn bare_check_uses_persisted_ci_options() {
    let temp = init_package(true);

    let write_status = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args([
            "init",
            "ci",
            "--platform",
            "forgejo",
            "--runtime",
            "nix",
            "--with-audit",
            "--with-deny",
        ])
        .status()
        .unwrap();
    assert!(write_status.success());

    let check_status = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args(["init", "ci", "--platform", "forgejo", "--check", "--diff"])
        .status()
        .unwrap();
    assert!(check_status.success());
}

#[test]
fn cli_flags_override_persisted_ci_values() {
    let temp = init_package(false);
    fs::write(
        temp.path().join("simit.toml"),
        r"[ci]
with_audit = false
",
    )
    .unwrap();

    let status = simit()
        .current_dir(temp.path())
        .args(["init", "ci", "--platform", "github", "--with-audit"])
        .status()
        .unwrap();
    assert!(status.success());

    let ci = read(&temp.path().join(".github/workflows/ci.yaml"));
    assert!(ci.contains("cargo-audit audit --db \"$db\" --no-fetch --stale"));

    let config = read(&temp.path().join("simit.toml"));
    assert!(config.contains("with_audit = true"));
}

#[test]
fn init_ci_write_preserves_existing_distribution_sections() {
    let temp = init_package(true);
    fs::write(
        temp.path().join("simit.toml"),
        r#"# keep this comment
[homebrew]
tap_url = "https://example.com/homebrew-demo.git"
download_repo = "foo/demo"

[chocolatey]
download_repo = "foo/demo"

[chocolatey.push]
source = "https://push.chocolatey.org/"

[scoop]
bucket_url = "https://example.com/scoop-demo.git"
download_repo = "foo/demo"
"#,
    )
    .unwrap();

    let status = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args([
            "init",
            "ci",
            "--platform",
            "forgejo",
            "--runtime",
            "nix",
            "--with-audit",
        ])
        .status()
        .unwrap();
    assert!(status.success());

    let config = read(&temp.path().join("simit.toml"));
    assert!(config.contains("# keep this comment"));
    assert!(config.contains("[homebrew]"));
    assert!(config.contains("tap_url = \"https://example.com/homebrew-demo.git\""));
    assert!(config.contains("[chocolatey]"));
    assert!(config.contains("[chocolatey.push]"));
    assert!(config.contains("[scoop]"));
    assert!(config.contains("with_audit = true"));
}

#[test]
fn check_fails_when_publish_workflow_is_missing() {
    let temp = init_package(true);

    let write_status = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args(["init", "ci", "--platform", "forgejo", "--publish-crates"])
        .status()
        .unwrap();
    assert!(write_status.success());

    fs::remove_file(temp.path().join(".forgejo/workflows/publish-crate.yaml")).unwrap();

    let output = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args(["init", "ci", "--platform", "forgejo", "--check"])
        .output()
        .unwrap();

    assert!(!output.status.success());
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("CI workflows are not up to date"));
    assert!(stderr.contains(".forgejo/workflows/publish-crate.yaml is missing"));
}

#[test]
fn simit_package_gets_self_check_step() {
    let temp = TempDir::new().unwrap();
    let root = temp.path();

    fs::write(
        root.join("Cargo.toml"),
        r#"[package]
name = "simit"
version = "0.1.0"
edition = "2024"
rust-version = "1.85"
"#,
    )
    .unwrap();
    fs::create_dir(root.join("src")).unwrap();
    fs::write(root.join("src/main.rs"), "fn main() {}\n").unwrap();
    fs::write(root.join("flake.nix"), "{}\n").unwrap();

    let status = simit_with_user_config(root)
        .current_dir(root)
        .args(["init", "ci", "--platform", "forgejo"])
        .status()
        .unwrap();
    assert!(status.success());

    let ci = read(&root.join(".forgejo/workflows/ci.yaml"));
    assert!(ci.contains("cargo run -- init ci --platform forgejo --runner atlas --check"));
    assert!(ci.contains("cargo run -- init flake --check"));
    assert!(!ci.contains("cargo run -- ci"));
}

#[test]
fn runtime_ci_namespace_cannot_be_used_as_the_old_generation_command() {
    let temp = init_package(false);
    for args in [vec!["ci"], vec!["ci", "--platform", "forgejo"]] {
        let output = simit_with_user_config(temp.path())
            .current_dir(temp.path())
            .args(args)
            .output()
            .unwrap();
        assert!(!output.status.success(), "{output:?}");
        assert!(String::from_utf8_lossy(&output.stderr).contains("Usage: simit ci"));
        assert!(!temp.path().join(".forgejo/workflows").exists());
        assert!(!temp.path().join(".github/workflows").exists());
    }
    let output = simit_with_user_config(temp.path())
        .args(["ci", "--help"])
        .output()
        .unwrap();
    assert!(output.status.success());
    assert!(String::from_utf8_lossy(&output.stdout).contains("nix-group"));
}

#[test]
fn old_init_ci_command_is_not_available() {
    let temp = init_package(false);

    let output = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args(["init-ci", "--platform", "forgejo"])
        .output()
        .unwrap();

    assert!(!output.status.success());
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("unrecognized subcommand 'init-ci'"));
}

fn assert_verified_cargo_tool(workflow: &str, tool: &str, version: &str) {
    let job_file: serde_yaml::Value = serde_yaml::from_str(workflow).unwrap();
    let run = job_file["jobs"]
        .as_mapping()
        .unwrap()
        .values()
        .filter_map(|job| job["steps"].as_sequence())
        .flatten()
        .filter_map(|step| step["run"].as_str())
        .find(|run| run.contains(&format!("test \"$(command -v {tool})\"")))
        .unwrap_or_else(|| panic!("missing verified installer for {tool}"));
    let resolve = format!("test \"$(command -v {tool})\" = \"$bin/{tool}\"");
    let probe = format!("PATH=\"$bin\" {tool} --version");
    assert!(run.contains("mktemp -d \"${RUNNER_TEMP:-${TMPDIR:-/tmp}}/simit-cargo-tools."));
    assert!(!run.contains("GITHUB_WORKSPACE"));
    assert!(
        !run.lines()
            .any(|line| line.contains("sha256sum") && line.contains("--strict"))
    );
    let mut remaining = run;
    for marker in [
        "Unsupported ",
        "-fsSL --retry 3",
        "sha256sum -c -",
        "shasum -a 256 -c -",
        "tar -xOzf",
        &resolve,
        &probe,
        ">> \"$GITHUB_PATH\"",
    ] {
        remaining = remaining
            .split_once(marker)
            .unwrap_or_else(|| panic!("missing or out of order: {marker}\n{run}"))
            .1;
    }
    assert!(run.contains(version));
    assert!(!run.contains("--strip-components"));
    assert!(!workflow.contains(&format!("cargo install {tool}")));
}

fn assert_verified_cargo_tools(workflow: &str) {
    for (tool, version) in [
        ("cargo-audit", "0.23.0"),
        ("cargo-deny", "0.18.3"),
        ("cargo-nextest", "0.9.100"),
    ] {
        assert_verified_cargo_tool(workflow, tool, version);
    }
    assert!(!workflow.contains("cargo install"));
}

#[test]
fn release_plz_migration_accepts_prebuilt_cargo_tools() {
    let temp = init_package(false);
    let generate = |args: &[&str]| {
        let output = simit()
            .env("HOME", temp.path())
            .env("XDG_CONFIG_HOME", temp.path().join("config"))
            .current_dir(temp.path())
            .args(["init", "ci", "--platform", "github", "--runtime", "cargo"])
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    };
    generate(&["--with-nextest", "--with-audit", "--with-deny"]);
    // Keep a project-owned copy so migration audits the installer commands
    // instead of skipping the generated workflow it is about to replace.
    let workflows = temp.path().join(".github/workflows");
    let mut ci: serde_yaml::Value =
        serde_yaml::from_str(&read(&workflows.join("ci.yaml"))).unwrap();
    ci["name"] = "Project Cargo workflow".into();
    fs::write(
        workflows.join("project-cargo.yaml"),
        serde_yaml::to_string(&ci).unwrap(),
    )
    .unwrap();
    generate(&["--publish-crates", "--publish-strategy", "release-plz"]);
    generate(&["--check", "--diff"]);
}

#[test]
fn optional_strict_flags_render_expected_steps() {
    let temp = init_package(false);

    let status = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args([
            "init",
            "ci",
            "--platform",
            "forgejo",
            "--with-msrv",
            "--with-audit",
            "--with-deny",
            "--with-docs",
        ])
        .status()
        .unwrap();
    assert!(status.success());

    let ci = read(&temp.path().join(".forgejo/workflows/ci.yaml"));
    assert_verified_cargo_tool(&ci, "cargo-audit", "0.23.0");
    assert!(ci.contains("      - name: Fetch RustSec advisory database"));
    assert!(ci.contains(
        "git -c http.lowSpeedLimit=1024 -c http.lowSpeedTime=30 clone --depth 1 https://github.com/RustSec/advisory-db.git \"$db\""
    ));
    assert!(ci.contains("cargo-audit audit --db \"$db\" --no-fetch --stale"));
    assert_verified_cargo_tool(&ci, "cargo-deny", "0.18.3");
    assert!(ci.contains("run: cargo-deny deny check bans licenses sources"));
    assert!(ci.contains("rustup toolchain install 1.85 --profile minimal"));
    assert!(ci.contains("cargo +1.85 check --all-targets --all-features"));
    assert!(ci.contains("run: cargo doc --no-deps --all-features"));
    assert!(!ci.contains("&>/dev/null"));

    let deny = read(&temp.path().join("deny.toml"));
    assert!(deny.contains("\"MIT\""));
    assert!(deny.contains("\"BSD-2-Clause\""));
    assert!(deny.contains("\"BSL-1.0\""));
    assert!(deny.contains("\"CC0-1.0\""));
    assert!(deny.contains("\"ISC\""));
    assert!(deny.contains("\"LicenseRef-UFL-1.0\""));
    assert!(deny.contains("\"Apache-2.0\""));
    assert!(deny.contains("\"OFL-1.1\""));
    assert!(deny.contains("\"Unicode-3.0\""));
    assert!(deny.contains("\"Unlicense\""));
    assert!(deny.contains("\"Zlib\""));
    assert!(deny.contains("allow-registry = [\"https://github.com/rust-lang/crates.io-index\"]"));
}

#[test]
fn forgejo_nix_homebrew_step_matches_hardened_shape() {
    let temp = init_package(true);
    fs::write(
        temp.path().join("simit.toml"),
        "[release]\ntag_prefix = 'v'\n",
    )
    .unwrap();

    let status = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args([
            "init",
            "ci",
            "--platform",
            "forgejo",
            "--runtime",
            "nix",
            "--with-artifacts",
            "--with-homebrew",
            "--homebrew-tap",
            "https://example.com/homebrew-demo.git",
            "--homebrew-description",
            "demo binary",
            "--homebrew-homepage",
            "https://example.com",
            "--homebrew-download-repo",
            "foo/demo",
            "--homebrew-binary",
            "demo",
            "--homebrew-binary",
            "demo-ui",
        ])
        .status()
        .unwrap();
    assert!(status.success());

    let workflow = read(
        &temp
            .path()
            .join(".forgejo/workflows/release-artifacts.yaml"),
    );
    assert_homebrew_run_block_indentation(&workflow);
    assert_release_integrity_steps(&workflow);
    assert!(workflow.contains("enable-openid-connect: true"));
    assert!(workflow.contains("name: Publish Homebrew tap"));
    assert!(workflow.contains("HOMEBREW_TAP_TOKEN: ${{ secrets.homebrew_tap_token }}"));
    assert!(workflow.contains("HOMEBREW_TAP_REPO: homebrew-demo"));
    assert!(workflow.contains("HOMEBREW_TAP_URL: https://example.com/homebrew-demo.git"));
    assert!(workflow.contains("set -euo pipefail"));
    assert!(
        workflow.contains(
            "HOMEBREW_TAP_TOKEN is required because Homebrew tap publishing is configured."
        )
    );
    assert!(workflow.contains("\"release/demo-${VERSION}-aarch64-darwin.tar.gz\""));
    assert!(!workflow.contains("\"release/demo-${VERSION}-x86_64-darwin.tar.gz\""));
    assert!(workflow.contains("\"release/demo-${VERSION}-aarch64-linux.tar.gz\""));
    assert!(workflow.contains("\"release/demo-${VERSION}-x86_64-linux.tar.gz\""));
    assert!(workflow.contains("credential_helper='!f() { echo username=caniko; echo \"password=$HOMEBREW_TAP_TOKEN\"; }; f'"));
    assert!(workflow.contains(
        "git -c credential.helper=\"$credential_helper\" clone \"$HOMEBREW_TAP_URL\" tap"
    ));
    assert!(!workflow.contains("https://$HOMEBREW_TAP_TOKEN"));
    assert!(workflow.contains("nix run '.#harbor-rs' -- brew bump \\"));
    assert!(workflow.contains("--name demo \\"));
    assert!(workflow.contains("--description 'demo binary' \\"));
    assert!(workflow.contains("--homepage 'https://example.com' \\"));
    assert!(workflow.contains("--license MIT \\"));
    assert!(workflow.contains("RELEASE_TAG=\"$VERSION\""));
    assert!(workflow.contains("VERSION=\"${VERSION#v}\""));
    assert!(workflow.contains("--archive \"darwin_arm=https://codeberg.org/foo/demo/releases/download/${RELEASE_TAG}/demo-${VERSION}-aarch64-darwin.tar.gz,release/demo-${VERSION}-aarch64-darwin.tar.gz\" \\"));
    assert!(!workflow.contains("--archive \"darwin_intel=https://codeberg.org/foo/demo/releases/download/${RELEASE_TAG}/demo-${VERSION}-x86_64-darwin.tar.gz,release/demo-${VERSION}-x86_64-darwin.tar.gz\" \\"));
    assert!(workflow.contains("--archive \"linux_arm=https://codeberg.org/foo/demo/releases/download/${RELEASE_TAG}/demo-${VERSION}-aarch64-linux.tar.gz,release/demo-${VERSION}-aarch64-linux.tar.gz\" \\"));
    assert!(workflow.contains("--archive \"linux_intel=https://codeberg.org/foo/demo/releases/download/${RELEASE_TAG}/demo-${VERSION}-x86_64-linux.tar.gz,release/demo-${VERSION}-x86_64-linux.tar.gz\" \\"));
    assert_eq!(workflow.matches("--binary ").count(), 2);
    assert!(workflow.contains("--binary demo \\"));
    assert!(workflow.contains("--binary demo-ui \\"));
    assert!(workflow.contains("if [ -z \"$(git status --porcelain -- Formula/demo.rb)\" ]; then"));
    assert!(workflow.contains("tap already contains demo ${VERSION}; nothing to push"));
    assert!(workflow.contains("git push origin \"HEAD:${DEFAULT_BRANCH}\""));

    let check_status = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args([
            "init",
            "ci",
            "--platform",
            "forgejo",
            "--runtime",
            "nix",
            "--with-artifacts",
            "--with-homebrew",
            "--homebrew-tap",
            "https://example.com/homebrew-demo.git",
            "--homebrew-description",
            "demo binary",
            "--homebrew-homepage",
            "https://example.com",
            "--homebrew-download-repo",
            "foo/demo",
            "--homebrew-binary",
            "demo",
            "--homebrew-binary",
            "demo-ui",
            "--check",
        ])
        .status()
        .unwrap();
    assert!(check_status.success());
}

#[test]
fn homebrew_rejects_cargo_runtime() {
    let temp = init_package(true);

    let output = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args([
            "init",
            "ci",
            "--platform",
            "forgejo",
            "--runtime",
            "cargo",
            "--with-homebrew",
            "--homebrew-tap",
            "https://example.com/homebrew-demo.git",
            "--homebrew-description",
            "demo binary",
            "--homebrew-homepage",
            "https://example.com",
            "--homebrew-download-repo",
            "foo/demo",
        ])
        .output()
        .unwrap();

    assert!(!output.status.success());
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("Homebrew tap publish requires --runtime nix"));
}

#[test]
fn homebrew_supports_github_platform() {
    let temp = init_package(true);

    let output = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args([
            "init",
            "ci",
            "--platform",
            "github",
            "--runtime",
            "nix",
            "--with-homebrew",
            "--homebrew-tap",
            "https://example.com/homebrew-demo.git",
            "--homebrew-description",
            "demo binary",
            "--homebrew-homepage",
            "https://example.com",
            "--homebrew-download-repo",
            "foo/demo",
        ])
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let workflow = read(&temp.path().join(".github/workflows/release-artifacts.yaml"));
    assert_yaml_parses(&workflow);
    assert!(workflow.contains("name: Publish Homebrew tap"));
    assert!(workflow.contains("https://github.com/foo/demo/releases/download/"));
    assert!(workflow.contains("VERSION=\"${GITHUB_REF_NAME:-"));
}

#[test]
fn github_chocolatey_flag_resolves_when_config_is_present() {
    let temp = init_package(false);
    write_chocolatey_config(temp.path());

    let status = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args([
            "init",
            "ci",
            "--platform",
            "github",
            "--with-chocolatey",
            "--windows-runner",
            "windows-latest",
        ])
        .status()
        .unwrap();

    assert!(status.success());
    let workflow = read(&temp.path().join(".github/workflows/release-artifacts.yaml"));
    assert_yaml_parses(&workflow);
    assert_release_integrity_steps(&workflow);
    assert!(workflow.contains("id-token: write"));
    assert!(workflow.contains("name: Release Artifacts"));
    assert!(workflow.contains("build-linux:"));
    assert!(workflow.contains("build-windows:"));
    assert!(workflow.contains("runs-on: windows-latest"));
    assert!(workflow.contains("target: x86_64-pc-windows-msvc"));
    assert!(workflow.contains("demo-$version-x86_64-windows.zip"));
    assert!(workflow.contains("name: Install Chocolatey"));
    assert!(workflow.contains("name: Publish Chocolatey package"));
    assert!(workflow.contains("CHOCOLATEY_API_KEY: ${{ secrets.chocolatey_api_key }}"));
    assert!(workflow.contains(
        "CHOCOLATEY_API_KEY is required because Chocolatey package publishing is configured."
    ));
    assert!(workflow.contains("simit dist chocolatey bump `"));
    assert!(workflow.contains("--archive \"x64=release/demo-$version-x86_64-windows.zip\" `"));
    assert!(workflow.contains("--push-source \"$env:CHOCO_PUSH_SOURCE\" `"));
}

#[test]
fn cargo_release_artifacts_set_up_nix_only_for_configured_nix_commands() {
    for (platform, config, needs_nix) in [
        ("github", "", false),
        ("forgejo", "", false),
        (
            "github",
            "[release.smoke]\ncommand = 'scripts/smoke'",
            false,
        ),
        (
            "github",
            "[release.smoke]\ncommand = 'env CI=1 nix run .#smoke --'",
            true,
        ),
        (
            "github",
            "[ci]\nextra_setup = ['if true; then nix-shell --run true; fi']",
            true,
        ),
    ] {
        let temp = init_package(true);
        fs::write(temp.path().join("simit.toml"), config).unwrap();
        let output = simit_with_user_config(temp.path())
            .env("HOME", temp.path())
            .current_dir(temp.path())
            .args([
                "init",
                "ci",
                "--platform",
                platform,
                "--runtime",
                "cargo",
                "--with-artifacts",
            ])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let workflow = read(
            &temp
                .path()
                .join(format!(".{platform}/workflows/release-artifacts.yaml")),
        );
        assert_yaml_parses(&workflow);
        assert_eq!(
            workflow.contains("install-nix-action@"),
            needs_nix,
            "{config}"
        );
        assert_release_integrity_steps(&workflow);
        assert!(workflow.contains("minisign-0.12-linux.tar.gz"));
        assert!(workflow.contains("/cosign/releases/download/v3.1.4/cosign-linux-"));
        assert_eq!(
            workflow.contains("apt-get install -y --no-install-recommends jq"),
            platform == "forgejo"
        );
        assert!(!workflow.contains("nixpkgs#minisign"));
        assert!(!workflow.contains("nixpkgs#cosign"));
        let find = |needle| workflow.find(needle).unwrap();
        assert!(find("> release/SHA256SUMS.txt") < find("minisign -S"));
        assert!(find("minisign -S") < find("minisign -V"));
        assert!(find("minisign -V") < find("cosign sign-blob"));
        assert!(workflow.contains("cosign sign-blob --yes --key \"$cosign_key\""));
        assert!(workflow.contains("cosign attest-blob --yes --key \"$cosign_key\""));
        if !needs_nix {
            for marker in ["nix ", "nix-shell", "NIX_CONFIG"] {
                assert!(!workflow.contains(marker), "{marker} in {workflow}");
            }
        }
    }
}

#[test]
fn release_artifact_workflow_runs_configured_smoke_before_publish() {
    let temp = init_package(true);
    write_release_smoke_config(temp.path());

    let status = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args([
            "init",
            "ci",
            "--platform",
            "forgejo",
            "--runtime",
            "nix",
            "--with-artifacts",
        ])
        .status()
        .unwrap();
    assert!(status.success());

    let workflow = read(
        &temp
            .path()
            .join(".forgejo/workflows/release-artifacts.yaml"),
    );
    assert_yaml_parses(&workflow);
    assert!(workflow.contains("name: Run release smoke checks"));
    assert!(!workflow.contains("FORCE_PUBLISH: ${{ inputs.force_publish }}"));
    assert!(!workflow.contains("inputs.force_publish"));
    assert!(workflow.contains("nix run .#release-smoke -- \"$VERSION\" release"));
    assert!(
        workflow
            .find("name: Generate signed checksums and provenance")
            .unwrap()
            < workflow.find("name: Run release smoke checks").unwrap()
    );
}

#[test]
fn github_chocolatey_flag_errors_when_config_is_absent() {
    let temp = init_package(false);

    let output = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args(["init", "ci", "--platform", "github", "--with-chocolatey"])
        .output()
        .unwrap();

    assert!(!output.status.success());
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("chocolatey.download_repo not set"));
}

#[test]
fn github_scoop_flag_resolves_when_config_is_present() {
    let temp = init_package(false);
    write_scoop_config(temp.path());

    let status = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args(["init", "ci", "--platform", "github", "--with-scoop"])
        .status()
        .unwrap();

    assert!(status.success());
    let workflow = read(&temp.path().join(".github/workflows/release-artifacts.yaml"));
    assert_yaml_parses(&workflow);
    assert!(workflow.contains("name: Release Artifacts"));
    assert!(workflow.contains("build-linux:"));
    assert!(workflow.contains("build-windows:"));
    assert!(workflow.contains("target: x86_64-pc-windows-msvc"));
    assert!(workflow.contains("target: aarch64-pc-windows-msvc"));
    assert!(workflow.contains("windows-${{ matrix.arch }}"));
    assert!(workflow.contains("name: Publish Scoop bucket"));
    assert!(workflow.contains("SCOOP_BUCKET_TOKEN: ${{ secrets.SCOOP_BUCKET_TOKEN }}"));
    assert!(
        workflow.contains(
            "SCOOP_BUCKET_TOKEN is required because Scoop bucket publishing is configured."
        )
    );
    assert!(workflow.contains(
        "git -c credential.helper=\"$credentialHelper\" clone \"$env:SCOOP_BUCKET_URL\" bucket"
    ));
    assert!(workflow.contains("simit dist scoop bump `"));
    assert!(workflow.contains("--archive \"x64=release/demo-$version-x86_64-windows.zip\" `"));
    assert!(workflow.contains("--archive \"arm64=release/demo-$version-aarch64-windows.zip\" `"));
}

#[test]
fn github_scoop_respects_no_arch_and_custom_archive_pattern() {
    let temp = init_package(false);
    fs::write(
        temp.path().join("simit.toml"),
        r#"[scoop]
bucket_url = "https://example.com/scoop-demo.git"
description = "demo binary"
homepage = "https://example.com/demo"
license = "MIT"
download_repo = "foo/demo"
archive_pattern = "demo-windows-{arch}-{version}.zip"

[scoop.architectures]
arm64 = false
"#,
    )
    .unwrap();

    let status = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args(["init", "ci", "--platform", "github", "--with-scoop"])
        .status()
        .unwrap();

    assert!(status.success());
    let workflow = read(&temp.path().join(".github/workflows/release-artifacts.yaml"));
    assert_yaml_parses(&workflow);
    assert!(workflow.contains("demo-windows-x86_64-$version.zip"));
    assert!(workflow.contains("--archive \"x64=release/demo-windows-x86_64-$version.zip\" `"));
    assert!(!workflow.contains("aarch64-pc-windows-msvc"));
    assert!(!workflow.contains("--archive \"arm64="));
}

#[test]
fn github_scoop_flag_errors_when_config_is_absent() {
    let temp = init_package(false);

    let output = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args(["init", "ci", "--platform", "github", "--with-scoop"])
        .output()
        .unwrap();

    assert!(!output.status.success());
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("scoop.bucket_url not set"));
}

#[test]
fn github_chocolatey_and_scoop_share_windows_artifacts() {
    let temp = init_package(false);
    write_windows_packager_config(temp.path());

    let status = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args([
            "init",
            "ci",
            "--platform",
            "github",
            "--with-chocolatey",
            "--with-scoop",
        ])
        .status()
        .unwrap();

    assert!(status.success());
    let workflow = read(&temp.path().join(".github/workflows/release-artifacts.yaml"));
    assert_yaml_parses(&workflow);
    assert_eq!(workflow.matches("build-windows:").count(), 1);
    assert_eq!(
        workflow
            .matches("run: cargo build --release --locked\n")
            .count(),
        1
    );
    assert_eq!(
        workflow
            .matches("run: cargo build --release --locked --target ${{ matrix.target }}")
            .count(),
        1
    );
    assert!(workflow.contains("name: Publish Chocolatey package"));
    assert!(workflow.contains("name: Publish Scoop bucket"));
    assert!(workflow.contains("needs: [validate, build-windows]"));
    assert!(workflow.contains(&format!("run: {}\n", simit::render::simit_cargo_install())));
    assert!(!workflow.contains("cargo install --locked simit\n"));
    let parsed: serde_yaml::Value = serde_yaml::from_str(&workflow).unwrap();
    for name in ["build-linux", "build-windows"] {
        assert_eq!(parsed["jobs"][name]["needs"].as_str(), Some("validate"));
    }
    for name in [
        "validate",
        "build-linux",
        "build-windows",
        "publish-windows-packages",
    ] {
        let job = &parsed["jobs"][name];
        assert!(job["if"].is_null(), "validation failure must skip {name}");
        let checkout = job["steps"]
            .as_sequence()
            .unwrap()
            .iter()
            .find(|step| step["name"].as_str() == Some("Checkout"))
            .unwrap();
        assert_eq!(checkout["with"]["ref"].as_str(), Some("${{ github.sha }}"));
        assert_eq!(
            checkout["with"]["persist-credentials"].as_bool(),
            Some(false)
        );
    }
    assert!(
        serde_yaml::to_string(&parsed["jobs"]["validate"])
            .unwrap()
            .contains("Signed tag commit does not match the checkout")
    );
    assert!(workflow.contains("pattern: windows-*"));

    let first = workflow;
    let second_status = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args([
            "init",
            "ci",
            "--platform",
            "github",
            "--with-chocolatey",
            "--with-scoop",
        ])
        .status()
        .unwrap();
    assert!(second_status.success());
    let second = read(&temp.path().join(".github/workflows/release-artifacts.yaml"));
    assert_eq!(first, second);
}

#[test]
fn github_chocolatey_scoop_and_homebrew_keep_single_linux_job() {
    let temp = init_package(true);
    fs::write(
        temp.path().join("simit.toml"),
        r#"[homebrew]
tap_url = "https://example.com/homebrew-demo.git"
description = "demo binary"
homepage = "https://example.com/demo"
license = "MIT"
download_repo = "foo/demo"

[chocolatey]
authors = "Example Maintainers"
description = "demo binary"
project_url = "https://example.com/demo"
download_repo = "foo/demo"

[scoop]
bucket_url = "https://example.com/scoop-demo.git"
description = "demo binary"
homepage = "https://example.com/demo"
license = "MIT"
download_repo = "foo/demo"
"#,
    )
    .unwrap();

    let status = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args([
            "init",
            "ci",
            "--platform",
            "forgejo",
            "--runtime",
            "nix",
            "--with-homebrew",
            "--with-chocolatey",
            "--with-scoop",
            "--windows-runner",
            "windows-atlas",
        ])
        .status()
        .unwrap();

    assert!(status.success());
    let workflow = read(
        &temp
            .path()
            .join(".forgejo/workflows/release-artifacts.yaml"),
    );
    assert_yaml_parses(&workflow);
    assert!(workflow.contains("build-linux:"));
    assert!(workflow.contains("runs-on: atlas"));
    assert!(!workflow.contains("uses: https://github.com/cachix/install-nix-action@v31"));
    assert!(workflow.contains("name: Publish Homebrew tap"));
    assert!(workflow.contains("build-windows:"));
    assert!(workflow.contains("runs-on: windows-atlas"));
    assert_eq!(workflow.matches("name: Build package").count(), 1);
    assert_eq!(workflow.matches("name: Publish Homebrew tap").count(), 1);
    assert_eq!(
        workflow.matches("name: Publish Chocolatey package").count(),
        1
    );
    assert_eq!(workflow.matches("name: Publish Scoop bucket").count(), 1);
}

#[test]
fn forgejo_requires_user_runner_config_when_no_override_exists() {
    let temp = init_package(false);
    write_chocolatey_config(temp.path());
    let isolated_home = TempDir::new().unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_simit"))
        .current_dir(temp.path())
        .env("HOME", isolated_home.path())
        .env("XDG_CONFIG_HOME", isolated_home.path().join(".xdg"))
        .env("XDG_DATA_HOME", common::data_home_path())
        .env("GIT_CONFIG_GLOBAL", isolated_home.path().join("gitconfig"))
        .env("GIT_CONFIG_NOSYSTEM", "true")
        .env("SIMIT_MAINTAINERS_GPG", common::maintainer_key_path())
        .args(["init", "ci", "--platform", "forgejo", "--with-chocolatey"])
        .output()
        .unwrap();

    assert!(!output.status.success());
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("simit user config"));
    assert!(stderr.contains("simit config init"));
}

#[test]
fn chocolatey_implies_artifacts_even_when_artifacts_false() {
    let temp = init_package(false);
    write_chocolatey_config(temp.path());

    let output = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args([
            "init",
            "ci",
            "--platform",
            "github",
            "--with-chocolatey",
            "--with-artifacts=false",
        ])
        .output()
        .unwrap();

    assert!(output.status.success());
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("--with-chocolatey implies --with-artifacts; enabling it."));
    assert!(
        temp.path()
            .join(".github/workflows/release-artifacts.yaml")
            .exists()
    );
}

#[test]
fn check_ignores_existing_deny_policy_customization() {
    let temp = init_package(false);

    let write_status = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args(["init", "ci", "--platform", "forgejo", "--with-deny"])
        .status()
        .unwrap();
    assert!(write_status.success());

    fs::write(temp.path().join("deny.toml"), "[licenses]\n").unwrap();

    let output = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args([
            "init",
            "ci",
            "--platform",
            "forgejo",
            "--with-deny",
            "--check",
        ])
        .output()
        .unwrap();

    assert!(output.status.success());
}

#[test]
fn forgejo_python_ci_applies_ci_cache_to_the_preinstalled_nix_environment() {
    let temp = init_python_project();
    let path = temp.path().join("simit.toml");
    let config = read(&path);
    fs::write(&path, format!("{config}\n[ci.cache]\nsubstituters = [\"https://ci-cache.example\"]\ntrusted_public_keys = [\"ci-cache.example:YWJj\"]\n\n[release.artifacts]\nsubstituters = [\"https://release-cache.example\"]\ntrusted_public_keys = [\"release-cache.example:YWJj\"]\n")).unwrap();
    let output = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args(["init", "ci", "--platform", "forgejo"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let workflow = read(&temp.path().join(".forgejo/workflows/ci.yaml"));
    let value: serde_yaml::Value = serde_yaml::from_str(&workflow).unwrap();
    let step = value["jobs"]["test"]["steps"]
        .as_sequence()
        .unwrap()
        .iter()
        .find(|step| step["name"] == "Configure preinstalled Nix caches")
        .expect("CI cache configuration step");
    assert_eq!(
        step["env"]["SIMIT_NIX_CACHE_CONFIG"].as_str().unwrap(),
        "substituters = https://ci-cache.example\ntrusted-public-keys = ci-cache.example:YWJj\n"
    );
    let env_file = temp.path().join("github-env");
    // The combined probe exceeds pipe capacity; an early-exit grep can make
    // printf receive SIGPIPE and hide the match under bash's pipefail.
    let existing = format!(
        "experimental-features = nix-command flakes\nSIMIT_NIX_CACHE\nsystem-features = kvm\n# \"quoted\" \\literal\n{}",
        "# x\n".repeat(24 * 1024)
    );
    let cache_config = format!(
        "{}{}",
        step["env"]["SIMIT_NIX_CACHE_CONFIG"].as_str().unwrap(),
        "# cache\n".repeat(12 * 1024)
    );
    let output = Command::new("bash")
        .args(["-e", "-o", "pipefail", "-c", step["run"].as_str().unwrap()])
        .env("GITHUB_ENV", &env_file)
        .env("NIX_CONFIG", &existing)
        .env("SIMIT_NIX_CACHE_CONFIG", &cache_config)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let exported = read(&env_file);
    assert!(exported.contains(&existing));
    assert!(exported.contains(&cache_config));
    assert!(exported.contains("substituters = https://ci-cache.example"));
    assert!(exported.contains("trusted-public-keys = ci-cache.example:YWJj"));
    assert!(!exported.contains("https://release-cache.example"));
    let lines: Vec<_> = exported.lines().collect();
    let delimiter = lines[0].strip_prefix("NIX_CONFIG<<").unwrap();
    assert_eq!(lines.last().unwrap(), &delimiter);
    assert!(!lines[1..lines.len() - 1].contains(&delimiter));
    assert!(!workflow.contains("cachix/install-nix-action"));
    assert_eq!(
        simit::config::ProjectConfig::load(temp.path())
            .unwrap()
            .release
            .artifacts
            .substituters,
        ["https://release-cache.example"]
    );
    assert!(
        simit_with_user_config(temp.path())
            .current_dir(temp.path())
            .args(["init", "ci", "--platform", "forgejo", "--check", "--diff"])
            .status()
            .unwrap()
            .success()
    );
}

#[test]
fn forgejo_python_uv_ci_uses_nix_checks() {
    let temp = init_python_project();

    let status = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args(["init", "ci", "--platform", "forgejo"])
        .status()
        .unwrap();
    assert!(status.success());

    let workflow = read(&temp.path().join(".forgejo/workflows/ci.yaml"));
    assert_yaml_parses(&workflow);
    assert!(workflow.contains("runs-on: atlas"));
    assert!(workflow.contains(&simit::render::flake_wiring_check()));
    assert!(!workflow.contains("nix run git+"));
    assert!(!workflow.contains("caniko/simit.git -- "));
    assert!(workflow.contains("nix flake check --no-build"));
    assert!(workflow.contains("nix build .#checks.x86_64-linux.offline-tests"));
    assert!(workflow.contains("nix build .#checks.x86_64-linux.typecheck"));
    assert!(!workflow.contains("cargo test"));
    assert!(!workflow.contains("CARGO_HOME"));
    assert!(
        !temp
            .path()
            .join(".forgejo/workflows/publish-crate.yaml")
            .exists()
    );
    assert!(
        !temp
            .path()
            .join(".forgejo/workflows/release-artifacts.yaml")
            .exists()
    );

    let check_status = simit_with_user_config(temp.path())
        .current_dir(temp.path())
        .args(["init", "ci", "--platform", "forgejo", "--check"])
        .status()
        .unwrap();
    assert!(check_status.success());
}

#[test]
fn python_ci_keeps_docker_setup_and_nix_installation_on_hosted_runners() {
    use std::fmt::Write as _;

    for (setup, hosted_only) in [("docker info", true), ("uv --version", false)] {
        let temp = init_python_project();
        let config = temp.path().join("simit.toml");
        let mut contents = read(&config);
        writeln!(
            contents,
            "runner_profile = 'canix-k8s-v1'\nrunner = 'ubuntu-24.04'\nextra_setup = ['{setup}']"
        )
        .unwrap();
        fs::write(config, contents).unwrap();
        let output = simit()
            .current_dir(temp.path())
            .args(["init", "ci", "--platform", "github"])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let workflow = read(&temp.path().join(".github/workflows/ci.yaml"));
        let yaml: serde_yaml::Value = serde_yaml::from_str(&workflow).unwrap();
        let job = &yaml["jobs"]["test"];
        let steps = job["steps"].as_sequence().unwrap();
        assert!(steps.iter().any(|step| step["run"] == setup));
        let install = steps
            .iter()
            .find(|step| step["name"] == "Install Nix")
            .unwrap();
        if hosted_only {
            assert_eq!(job["runs-on"], "ubuntu-24.04");
            assert!(install.get("if").is_none());
            assert!(!workflow.contains("ARC image preflight"));
            assert!(!workflow.contains("quarantined NAR output"));
        } else {
            assert!(
                job["runs-on"]
                    .as_str()
                    .unwrap()
                    .contains("canix-k8s-cpu-v1")
            );
            assert!(install.get("if").is_some());
            assert!(workflow.contains("ARC image preflight"));
        }
        assert!(workflow.contains("github.event.pull_request.head.sha || github.sha"));
        assert_eq!(
            simit::registry::audit_ci(temp.path()).unwrap().status,
            simit::registry::FeatureStatus::Managed
        );
    }
}

#[test]
fn python_ci_component_selection_is_granular() {
    let temp = init_python_project();
    fs::write(
        temp.path().join("simit.toml"),
        r#"[flake]
scope = "full"
mode = "custom"
backend = "py-harbor"

[flake.expected_outputs]
checks = ["offline-tests", "typecheck"]

[ci]
runtime = "nix"
components = ["checks"]
"#,
    )
    .unwrap();

    let status = simit()
        .current_dir(temp.path())
        .args(["init", "ci", "--platform", "github"])
        .status()
        .unwrap();
    assert!(status.success());

    let workflow = read(&temp.path().join(".github/workflows/ci.yaml"));
    assert!(workflow.contains(
        "group: ${{ github.workflow_ref }}-${{ github.event_name }}-${{ github.head_ref || github.ref_name }}"
    ));
    assert!(workflow.contains("nix build .#checks.x86_64-linux.offline-tests"));
    assert!(!workflow.contains("Check generated flake wiring"));
    assert!(!workflow.contains("Check flake evaluation"));
    assert!(!workflow.contains("CARGO_HOME"));
    let check = simit()
        .current_dir(temp.path())
        .args(["init", "ci", "--check"])
        .output()
        .unwrap();
    assert!(
        check.status.success(),
        "{}",
        String::from_utf8_lossy(&check.stderr)
    );
}

#[test]
fn python_publish_uses_configured_pypi_token_secret() {
    let temp = init_python_project();
    fs::write(
        temp.path().join("simit.toml"),
        r#"[flake]
scope = "full"
mode = "custom"
backend = "py-harbor"

[flake.expected_outputs]
checks = ["offline-tests", "typecheck"]

[ci]
runtime = "nix"
with_pypi_publish = true
pypi_token_secret = "PYPI_API_TOKEN"
"#,
    )
    .unwrap();

    let status = simit()
        .current_dir(temp.path())
        .args(["init", "ci", "--platform", "github"])
        .status()
        .unwrap();
    assert!(status.success());

    let workflow = read(&temp.path().join(".github/workflows/publish-pypi.yaml"));
    assert!(workflow.contains("UV_PUBLISH_TOKEN: ${{ secrets.PYPI_API_TOKEN }}"));
    assert!(!workflow.contains("secrets.PYPI_TOKEN"));
    assert!(workflow.contains("Tag must be an exact semver version"));
    assert!(workflow.contains("builtins.fromTOML"));
    assert!(!read(&temp.path().join(".github/workflows/ci.yaml")).contains("Validate release tag"));

    let config = read(&temp.path().join("simit.toml")).replace(
        "pypi_token_secret = \"PYPI_API_TOKEN\"",
        "pypi_trusted_publishing = true",
    );
    fs::write(temp.path().join("simit.toml"), config).unwrap();
    assert!(
        simit()
            .current_dir(temp.path())
            .args(["init", "ci", "--platform", "github"])
            .status()
            .unwrap()
            .success()
    );

    let workflow = read(&temp.path().join(".github/workflows/publish-pypi.yaml"));
    assert_yaml_parses(&workflow);
    assert!(workflow.contains("environment: pypi"));
    assert!(workflow.contains("contents: read"));
    assert!(workflow.contains("id-token: write"));
    assert!(workflow.contains("uv publish --trusted-publishing always"));
    assert!(!workflow.contains("UV_PUBLISH_TOKEN"));
}

#[test]
#[cfg(unix)]
fn pypi_publishers_validate_the_configured_tag_prefix_before_version_lookup() {
    use simit::cli::{Platform, Runtime};
    use simit::release_identity::TagPrefix;
    use simit::render::ci::{CiOptions, maturin_publish_file, python_publish_file};
    use simit::user_config::ResolvedRunner;
    use std::os::unix::fs::PermissionsExt;
    let temp = TempDir::new().unwrap();
    let nix = temp.path().join("nix");
    fs::write(
        &nix,
        "#!/bin/sh\nprintf '%s' \"${FIXTURE_VERSION:-1.2.3}\"\n",
    )
    .unwrap();
    fs::set_permissions(&nix, fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!(
        "{}:{}",
        temp.path().display(),
        std::env::var("PATH").unwrap()
    );
    let runner = ResolvedRunner {
        name: None,
        labels: vec!["ubuntu-24.04".into()],
    };
    for (prefix, expected) in [(TagPrefix::V, "v1.2.3"), (TagPrefix::None, "1.2.3")] {
        let options = CiOptions {
            tag_prefix: prefix,
            ..Default::default()
        };
        for platform in [Platform::Github, Platform::Forgejo] {
            for file in [
                python_publish_file(platform, Runtime::Nix, &runner, &options).unwrap(),
                maturin_publish_file(platform, Runtime::Nix, &runner, &options, ".").unwrap(),
            ] {
                let workflow: serde_yaml::Value = serde_yaml::from_str(&file.content).unwrap();
                assert_eq!(
                    workflow["on"]["push"]["tags"][0].as_str(),
                    Some(if prefix == TagPrefix::V {
                        "v[0-9]*"
                    } else {
                        "[0-9]*"
                    })
                );
                let script = workflow["jobs"]["publish"]["steps"]
                    .as_sequence()
                    .unwrap()
                    .iter()
                    .find(|step| step["name"] == "Validate release tag")
                    .unwrap()["run"]
                    .as_str()
                    .unwrap();
                for (tag, success) in [
                    (expected, true),
                    (
                        if prefix == TagPrefix::V {
                            "1.2.3"
                        } else {
                            "v1.2.3"
                        },
                        false,
                    ),
                    ("v1.2", false),
                    ("v1.2.3;exit 0", false),
                ] {
                    let output = Command::new("bash")
                        .args(["-euo", "pipefail", "-c", script])
                        .env("PATH", &path)
                        .env("GITHUB_REF_NAME", tag)
                        .output()
                        .unwrap();
                    assert_eq!(output.status.success(), success, "{tag}: {output:?}");
                }
                let output = Command::new("bash")
                    .args(["-euo", "pipefail", "-c", script])
                    .env("PATH", &path)
                    .env("GITHUB_REF_NAME", expected)
                    .env("FIXTURE_VERSION", "1.2.4")
                    .output()
                    .unwrap();
                assert!(!output.status.success(), "{output:?}");
            }
        }
    }
}

#[test]
fn pypi_maturin_nested_pyproject() {
    use simit::cli::{Platform, Runtime};
    use simit::render::ci::{CiOptions, maturin_publish_file};
    use simit::user_config::ResolvedRunner;
    let runner = ResolvedRunner {
        name: None,
        labels: vec!["ubuntu-24.04".into()],
    };
    let file = maturin_publish_file(
        Platform::Github,
        Runtime::Nix,
        &runner,
        &CiOptions::default(),
        "packages/demo",
    )
    .unwrap();
    assert!(file.content.contains("./packages/demo/pyproject.toml"));
    assert!(file.content.contains("working-directory: packages/demo"));
}

#[test]
fn python_poetry_dynamic_version_generates_convergent_publish_workflow() {
    let temp = init_python_project();
    fs::write(
        temp.path().join("pyproject.toml"),
        "[project]\nname = 'hybrid'\ndynamic = ['version']\n[tool.poetry]\nname = 'hybrid'\nversion = '1.2.3'\n",
    )
    .unwrap();
    fs::write(
        temp.path().join("simit.toml"),
        "[flake]\nmode = 'custom'\nbackend = 'py-harbor'\n[ci]\nruntime = 'nix'\nwith_pypi_publish = true\npypi_token_secret = 'PYPI_API_TOKEN'\n",
    )
    .unwrap();
    assert!(
        simit()
            .current_dir(temp.path())
            .args(["init", "ci", "--platform", "github"])
            .status()
            .unwrap()
            .success()
    );
    let workflow = read(&temp.path().join(".github/workflows/publish-pypi.yaml"));
    assert_yaml_parses(&workflow);
    assert!(workflow.contains("metadata.tool.poetry.version"));
    assert!(workflow.contains("builtins.elem \"version\""));
    assert!(
        simit()
            .current_dir(temp.path())
            .args(["init", "ci", "--platform", "github", "--check"])
            .status()
            .unwrap()
            .success()
    );
}

#[test]
fn generates_crow_yaml_and_jsonnet_without_a_crow_cli() {
    let project = init_package(false);
    let output = simit()
        .current_dir(project.path())
        .args([
            "init",
            "ci",
            "--ci-provider",
            "crow",
            "--runner",
            "crow-agent",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let yaml = read(&project.path().join(".crow/build.yaml"));
    assert!(yaml.contains("name: build"));
    assert!(yaml.contains("labels:"));
    assert!(yaml.contains("platform:"));

    let project = init_package(false);
    let output = simit()
        .current_dir(project.path())
        .args([
            "init",
            "ci",
            "--ci-provider",
            "crow",
            "--crow-format",
            "jsonnet",
            "--runner",
            "crow-agent",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        read(&project.path().join(".crow/build.jsonnet")).starts_with("// Generated by simit.")
    );
}

fn local_gate_project(local_gate: bool) -> TempDir {
    let temp = init_package(true);
    write_local_gate_config(temp.path(), local_gate);
    temp
}

fn write_local_gate_config(root: &Path, local_gate: bool) {
    fs::write(
        root.join("simit.toml"),
        format!(
            r#"[ci]
platform = "github"
provider = "actions"
runtime = "nix"
with_nextest = true
with_deny = true
local_gate = {local_gate}
nix_builds = [".#oci api"]

[ci.nix_build]
max_jobs = 1
cores = 2
"#
        ),
    )
    .unwrap();
}

fn run_init_ci(root: &Path, check: bool) -> std::process::Output {
    let mut command = simit();
    command.current_dir(root).args([
        "init",
        "ci",
        "--platform",
        "github",
        "--ci-provider",
        "actions",
    ]);
    if check {
        command.arg("--check");
    }
    command.output().unwrap()
}

fn assert_ok(output: &std::process::Output) {
    assert!(
        output.status.success(),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn local_gate_script_mirrors_ci_steps_without_runner_state() {
    let temp = local_gate_project(true);
    assert_ok(&run_init_ci(temp.path(), false));
    let script_path = temp.path().join("scripts/ci-local.sh");
    let script = read(&script_path);

    assert!(script.contains("# Generated by simit. Manual edits will be reported as ci=drift."));
    assert!(script.contains("cargo nextest run"));
    assert!(script.contains("cargo clippy"));
    assert!(script.contains("cargo deny check"));
    // The CI matrix step is runner-bound; the local build is explicit and quoted.
    assert!(script.contains(
        "nix build --no-link --no-update-lock-file --max-jobs 1 --cores 2 --print-build-logs '\\''.#oci api'\\''"
    ));
    for runner_only in [
        "$GITHUB_",
        "${{",
        "git config --global",
        "CARGO_HOME: \"/tmp",
    ] {
        assert!(
            !script.contains(runner_only),
            "{runner_only} leaked:\n{script}"
        );
    }
    assert_eq!(script.matches("step 'Format check'").count(), 1, "{script}");

    assert_ok(
        &Command::new("bash")
            .arg("-n")
            .arg(&script_path)
            .output()
            .unwrap(),
    );
    let listed = Command::new("bash")
        .arg(&script_path)
        .arg("--list")
        .output()
        .unwrap();
    assert_ok(&listed);
    let listed = String::from_utf8(listed.stdout).unwrap();
    assert!(listed.contains("Format check"), "{listed}");
    assert!(listed.contains("Nix build .#oci api"), "{listed}");

    assert_ok(&run_init_ci(temp.path(), true));
    fs::write(&script_path, format!("{script}echo hand edit\n")).unwrap();
    assert!(!run_init_ci(temp.path(), true).status.success());
}

#[test]
fn local_gate_is_opt_in_and_disabling_it_retires_the_script() {
    let temp = local_gate_project(false);
    assert_ok(&run_init_ci(temp.path(), false));
    let script_path = temp.path().join("scripts/ci-local.sh");
    assert!(!script_path.exists());

    write_local_gate_config(temp.path(), true);
    assert_ok(&run_init_ci(temp.path(), false));
    assert!(script_path.exists());
    write_local_gate_config(temp.path(), false);
    assert!(!run_init_ci(temp.path(), true).status.success());
    assert_ok(&run_init_ci(temp.path(), false));
    assert!(!script_path.exists());
}

fn write_local_gate_steps(root: &Path, local_gate: bool, steps: &str) {
    write_local_gate_config(root, local_gate);
    let config = read(&root.join("simit.toml")).replacen(
        "\n[ci.nix_build]",
        &format!("local_gate_steps = [{steps}]\n\n[ci.nix_build]"),
        1,
    );
    fs::write(root.join("simit.toml"), config).unwrap();
}

#[test]
fn local_gate_steps_follow_ci_steps_and_are_drift_checked() {
    let temp = init_package(true);
    let browser = r#"{ name = "Browser suite", run = "CI=1 bash -euc 'npm test'" }"#;
    write_local_gate_steps(temp.path(), true, browser);
    assert_ok(&run_init_ci(temp.path(), false));
    let script_path = temp.path().join("scripts/ci-local.sh");
    let script = read(&script_path);
    let step = script
        .find("step 'Browser suite' 'CI=1 bash -euc '\\''npm test'\\'''\n")
        .expect(&script);
    assert!(script.find("step 'Nix build .#oci api'").unwrap() < step);
    assert_eq!(
        simit::config::ProjectConfig::load(temp.path())
            .unwrap()
            .ci
            .local_gate_steps
            .len(),
        1
    );
    let listed = Command::new("bash")
        .arg(&script_path)
        .arg("--list")
        .output()
        .unwrap();
    assert_ok(&listed);
    let listed = String::from_utf8(listed.stdout).unwrap();
    assert!(listed.trim_end().ends_with("Browser suite"), "{listed}");

    assert_ok(&run_init_ci(temp.path(), true));
    write_local_gate_steps(
        temp.path(),
        true,
        r#"{ name = "Browser suite", run = "npm test" }"#,
    );
    assert!(!run_init_ci(temp.path(), true).status.success());
}

#[test]
fn local_gate_steps_require_local_gate_and_unique_names() {
    let temp = init_package(true);
    for (local_gate, steps, error) in [
        (
            false,
            r#"{ name = "Browser suite", run = "npm test" }"#,
            "requires [ci].local_gate = true",
        ),
        (
            true,
            r#"{ name = "a", run = "true" }, { name = "a", run = "false" }"#,
            "duplicate name `a`",
        ),
        (
            true,
            r#"{ name = " ", run = "true" }"#,
            "non-empty single lines",
        ),
        (
            true,
            r#"{ name = "a", run = " " }"#,
            "run must not be empty",
        ),
    ] {
        write_local_gate_steps(temp.path(), local_gate, steps);
        let output = run_init_ci(temp.path(), false);
        assert!(!output.status.success(), "{steps}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(error), "{steps}: {stderr}");
    }
}

#[test]
fn prebuild_only_accepts_crow_options_only_for_a_crow_prebuild() {
    let crow = r#"[prebuild]
provider = "crow"
nix_builds = [".#packages.x86_64-linux.server"]

[ci]
provider = "crow"
platform = "github"
runtime = "nix"

[ci.crow]
nix_image = "nixos/nix:2.34.8"
"#;
    let temp = init_flake_only();
    fs::write(temp.path().join("simit.toml"), crow).unwrap();
    let prebuild_only = |extra: &[&str]| {
        simit()
            .current_dir(temp.path())
            .args(["init", "ci", "--prebuild-only"])
            .args(extra)
            .output()
            .unwrap()
    };
    let generated = prebuild_only(&["--ci-provider", "crow"]);
    assert!(
        generated.status.success(),
        "{}",
        String::from_utf8_lossy(&generated.stderr)
    );
    assert!(temp.path().join(".crow/prebuild.yaml").exists());
    assert!(
        prebuild_only(&["--ci-provider", "crow", "--check"])
            .status
            .success()
    );
    assert!(
        prebuild_only(&["--crow-format", "yaml", "--check"])
            .status
            .success()
    );

    // A GitHub prebuild still rejects Crow-only options, and Actions stays accepted.
    fs::write(
        temp.path().join("simit.toml"),
        "[ci]\nplatform = 'github'\nprovider = 'actions'\nruntime = 'nix'\nrunner = 'ubuntu-24.04'\nnix_builds = ['.#default']\n[prebuild]\npublish_attic = false\n[prebuild.system_runners]\nx86_64-linux = 'ubuntu-24.04'\n",
    )
    .unwrap();
    let rejected = prebuild_only(&["--ci-provider", "crow"]);
    assert!(!rejected.status.success());
    assert!(
        String::from_utf8_lossy(&rejected.stderr)
            .contains("require [prebuild] provider = \"crow\""),
        "{}",
        String::from_utf8_lossy(&rejected.stderr)
    );
    assert!(!prebuild_only(&["--crow-format", "yaml"]).status.success());
    let actions = prebuild_only(&["--ci-provider", "actions"]);
    assert!(
        actions.status.success(),
        "{}",
        String::from_utf8_lossy(&actions.stderr)
    );
}

#[test]
fn native_system_runners_persist_without_a_runner_and_pass_the_next_check() {
    let ci = "platform = \"github\"\nruntime = \"nix\"\nnix_builds = [\".#default\"]\n";
    let runners = "\"x86_64-linux\" = \"ubuntu-24.04\"\n";
    for (path, config) in [
        (
            "simit.toml",
            format!("[ci]\n{ci}\n[ci.nix_system_runners]\n{runners}"),
        ),
        (
            "Cargo.toml",
            format!(
                "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\nrust-version = \"1.85\"\nlicense = \"MIT\"\n\n\
                 [package.metadata.simit.ci]\n{ci}\n[package.metadata.simit.ci.nix_system_runners]\n{runners}"
            ),
        ),
    ] {
        let temp = init_package(true);
        fs::write(temp.path().join(path), config).unwrap();
        let output = simit()
            .current_dir(temp.path())
            .args(["init", "ci"])
            .output()
            .unwrap();
        assert!(output.status.success(), "{path}: {output:?}");
        let persisted = read(&temp.path().join(path));
        assert!(!persisted.contains("\nrunner ="), "{path}:\n{persisted}");
        assert!(
            persisted.contains("nix_system_runners = { x86_64-linux = \"ubuntu-24.04\" }"),
            "{path}:\n{persisted}"
        );
        let check = simit()
            .current_dir(temp.path())
            .args(["init", "ci", "--check"])
            .output()
            .unwrap();
        assert!(check.status.success(), "{path}: {check:?}");
    }
}

#[test]
fn manual_gates_audit_clean_and_supersede_inferred_required_gates() {
    let temp = init_package(true);
    let config = |gates: &str| {
        format!("[ci]\nplatform = \"github\"\nprovider = \"actions\"\nruntime = \"nix\"\n{gates}\n")
    };
    let write = |text: String| fs::write(temp.path().join("simit.toml"), text).unwrap();
    let init = || {
        let output = simit()
            .current_dir(temp.path())
            .args(["init", "ci"])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    write(config(
        "required_gates = [{ id = \"boot\", run = \"nix run .#boot\" }]",
    ));
    init();
    let ci = temp.path().join(".github/workflows/ci.yaml");
    assert!(
        fs::read_to_string(&ci)
            .unwrap()
            .contains("Required gate boot")
    );
    // Moving the gate to manual_gates must not re-infer it from the old ci.yaml.
    write(config(
        "manual_gates = [{ id = \"boot\", run = \"nix run .#boot\" }]",
    ));
    init();
    assert!(
        !fs::read_to_string(&ci)
            .unwrap()
            .contains("Required gate boot")
    );
    assert!(
        temp.path()
            .join(".github/workflows/manual-gates.yaml")
            .is_file()
    );
    let output = simit()
        .current_dir(temp.path())
        .args(["projects", "audit", ".", "--json"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
}

const TARGET_SMOKE_CONFIG: &str = r#"[ci]
platform = "github"
provider = "actions"
runtime = "nix"

[[ci.target_smokes]]
id = "windows"
nix_build = ".#packages.x86_64-linux.sorrel-windows-smoke"
runner = "windows-2025"
shell = "pwsh"
run = "./smoke/windows.ps1"
timeout_minutes = 25
env = { SORREL_LOG = "info" }
artifacts = { name = "windows-smoke", paths = ["smoke-out/**"], retention_days = 7 }

[[ci.target_smokes]]
id = "macos"
nix_build = ".#packages.aarch64-darwin.app"
runner = "macos-15"
run = "./smoke/mac.sh"
"#;

fn init_target_smokes(config: &str, args: &[&str]) -> (TempDir, std::process::Output) {
    let temp = init_package(true);
    fs::write(temp.path().join("simit.toml"), config).unwrap();
    let output = simit()
        .current_dir(temp.path())
        .args(["init", "ci"])
        .args(args)
        .output()
        .unwrap();
    (temp, output)
}

#[test]
fn target_smokes_render_build_and_smoke_jobs_and_round_trip() {
    let (temp, output) = init_target_smokes(TARGET_SMOKE_CONFIG, &[]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let path = temp.path().join(".github/workflows/target-smokes.yaml");
    let text = fs::read_to_string(&path).unwrap();
    let yaml: serde_yaml::Value = serde_yaml::from_str(&text).unwrap();
    // Same trigger, permission and concurrency conventions as ordinary CI.
    assert!(yaml["on"]["pull_request"].is_null());
    assert!(yaml["on"]["push"]["branches"].is_sequence());
    assert_eq!(yaml["permissions"]["contents"].as_str(), Some("read"));
    assert!(yaml["concurrency"]["cancel-in-progress"].as_bool().unwrap());
    // Two smoke jobs per entry plus the docs-only gate.
    assert_eq!(yaml["jobs"].as_mapping().unwrap().len(), 5);

    let build = &yaml["jobs"]["build-target-smoke-windows"];
    assert_eq!(build["permissions"]["contents"].as_str(), Some("read"));
    assert!(build["runs-on"].as_str().unwrap().starts_with("ubuntu"));
    assert!(
        text.contains("nix build .#packages.x86_64-linux.sorrel-windows-smoke --out-link result")
    );
    assert!(text.contains("cp -rL result/. target-smoke-windows/"));
    assert!(text.contains("cachix/install-nix-action@"));

    let smoke = &yaml["jobs"]["target-smoke-windows"];
    assert_eq!(
        smoke["needs"],
        serde_yaml::to_value(["changes", "build-target-smoke-windows"]).unwrap()
    );
    assert_eq!(smoke["runs-on"].as_str(), Some("windows-2025"));
    assert_eq!(smoke["permissions"]["contents"].as_str(), Some("read"));
    assert_eq!(smoke["timeout-minutes"].as_u64(), Some(40));
    assert_eq!(
        smoke["env"]["SIMIT_TARGET_SMOKE_DIR"].as_str(),
        Some("${{ github.workspace }}/target-smoke-windows")
    );
    let steps = smoke["steps"].as_sequence().unwrap();
    let step = |name: &str| {
        steps
            .iter()
            .find(|step| step["name"].as_str().is_some_and(|n| n.starts_with(name)))
            .unwrap_or_else(|| panic!("no step {name}: {text}"))
    };
    assert!(
        step("Checkout")["uses"]
            .as_str()
            .unwrap()
            .starts_with("actions/checkout@")
    );
    let download = step("Download build output");
    assert!(
        download["uses"]
            .as_str()
            .unwrap()
            .starts_with("actions/download-artifact@")
    );
    assert_eq!(
        download["with"]["name"].as_str(),
        Some("target-smoke-windows")
    );
    assert_eq!(
        download["with"]["path"].as_str(),
        Some("target-smoke-windows")
    );
    let run = step("Target smoke windows");
    assert_eq!(run["shell"].as_str(), Some("pwsh"));
    assert_eq!(run["env"]["SORREL_LOG"].as_str(), Some("info"));
    assert_eq!(run["timeout-minutes"].as_u64(), Some(25));
    assert_eq!(
        run["run"].as_str().map(str::trim),
        Some("./smoke/windows.ps1")
    );
    let upload = step("Retain required gate evidence");
    assert!(upload["if"].as_str().unwrap().starts_with("always()"));
    assert!(
        upload["uses"]
            .as_str()
            .unwrap()
            .starts_with("actions/upload-artifact@")
    );
    assert_eq!(upload["with"]["name"].as_str(), Some("windows-smoke"));
    assert_eq!(upload["with"]["retention-days"].as_u64(), Some(7));

    // Every action is pinned to a commit with a version comment.
    for line in text
        .lines()
        .filter(|line| line.trim_start().starts_with("uses:"))
    {
        let (_, pinned) = line.split_once('@').expect(line);
        assert!(
            pinned.len() > 40 && pinned[..40].bytes().all(|b| b.is_ascii_hexdigit()),
            "{line}"
        );
        assert!(pinned.contains("# v"), "{line}");
    }

    // Defaults: bash shell, 30-minute timeout, no artifacts.
    let mac = &yaml["jobs"]["target-smoke-macos"];
    assert_eq!(mac["runs-on"].as_str(), Some("macos-15"));
    assert_eq!(mac["timeout-minutes"].as_u64(), Some(45));
    assert!(!text.contains("target-smoke-macos\n        if: always()"));
    assert!(
        mac["steps"]
            .as_sequence()
            .unwrap()
            .iter()
            .any(|s| s["shell"].as_str() == Some("bash"))
    );

    // Ordinary CI is untouched; the config round-trips and passes --check.
    let ci = fs::read_to_string(temp.path().join(".github/workflows/ci.yaml")).unwrap();
    assert!(!ci.contains("target-smoke"), "{ci}");
    let config = fs::read_to_string(temp.path().join("simit.toml")).unwrap();
    assert!(config.contains("target_smokes"), "{config}");
    assert!(config.contains("sorrel-windows-smoke"), "{config}");
    let check = simit()
        .current_dir(temp.path())
        .args(["init", "ci", "--check"])
        .output()
        .unwrap();
    assert!(
        check.status.success(),
        "{}",
        String::from_utf8_lossy(&check.stderr)
    );
    // Drift is detected, and removing the config removes the workflow.
    fs::write(&path, format!("{text}# drift\n")).unwrap();
    let check = simit()
        .current_dir(temp.path())
        .args(["init", "ci", "--check"])
        .output()
        .unwrap();
    assert!(!check.status.success());
    fs::write(
        temp.path().join("simit.toml"),
        "[ci]\nplatform = \"github\"\nprovider = \"actions\"\nruntime = \"nix\"\n",
    )
    .unwrap();
    let output = simit()
        .current_dir(temp.path())
        .args(["init", "ci"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!path.exists());
}

#[test]
fn target_smokes_reject_invalid_config_and_unsupported_backends() {
    let smoke = |fields: &str| {
        format!(
            "[ci]\nplatform = \"github\"\nprovider = \"actions\"\nruntime = \"nix\"\n[[ci.target_smokes]]\nid = \"w\"\nnix_build = \".#x\"\nrunner = \"windows-2025\"\nrun = \"./s.ps1\"\n{fields}"
        )
    };
    let cases = [
        (smoke("shell = \"cmd\"\n"), "cmd"),
        (smoke("timeout_minutes = 0\n"), "timeout_minutes"),
        (
            smoke("env = { SIMIT_TARGET_SMOKE_DIR = \"x\" }\n"),
            "SIMIT_TARGET_SMOKE_DIR",
        ),
        (
            smoke("artifacts = { name = \"target-smoke-w\", paths = [\"o\"] }\n"),
            "unique",
        ),
        (
            smoke(
                "[[ci.target_smokes]]\nid = \"w\"\nnix_build = \".#y\"\nrunner = \"macos-15\"\nrun = \"./m\"\n",
            ),
            "duplicate",
        ),
        (
            smoke(
                "[[ci.target_smokes]]\nid = \"W\"\nnix_build = \".#y\"\nrunner = \"macos-15\"\nrun = \"./m\"\n",
            ),
            "duplicate",
        ),
        (
            smoke(
                "[[ci.target_smokes]]\nid = \"bad id\"\nnix_build = \".#y\"\nrunner = \"macos-15\"\nrun = \"./m\"\n",
            ),
            "must match",
        ),
        (
            smoke(
                "[[ci.target_smokes]]\nid = \"e\"\nnix_build = \" \"\nrunner = \"macos-15\"\nrun = \"./m\"\n",
            ),
            "nix_build",
        ),
        (
            smoke(
                "[[ci.target_smokes]]\nid = \"e\"\nnix_build = \".#y\"\nrunner = \"macos-15\"\nrun = \"\"\n",
            ),
            "run",
        ),
        (
            smoke(
                "[[ci.target_smokes]]\nid = \"e\"\nnix_build = \".#y\"\nrunner = \"bad runner!\"\nrun = \"./m\"\n",
            ),
            "runner",
        ),
        (
            smoke("").replace(
                "platform = \"github\"\nprovider = \"actions\"",
                "platform = \"forgejo\"\nprovider = \"actions\"",
            ),
            "GitHub Actions",
        ),
    ];
    for (config, needle) in cases {
        let (_temp, output) = init_target_smokes(&config, &[]);
        assert!(!output.status.success(), "{config}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(needle), "{needle}: {stderr}");
    }
}

#[test]
fn target_smokes_render_for_nix_only_ci() {
    let config = TARGET_SMOKE_CONFIG.replacen(
        "runtime = \"nix\"\n",
        "runtime = \"nix\"\nnix_builds = [\".#x\"]\n\n[ci.nix_build]\nonly = true\n",
        1,
    );
    let (temp, output) = init_target_smokes(&config, &[]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        temp.path()
            .join(".github/workflows/target-smokes.yaml")
            .is_file()
    );
}

const NATIVE_TESTS_CONFIG: &str = r#"[ci]
platform = "github"
provider = "actions"
runtime = "nix"
push_branches = ["trunk"]

[[ci.native_tests]]
id = "windows"
runner = "windows-2025"
env = { RUST_BACKTRACE = "1" }
timeout_minutes = 45
setup = """
echo "FETCHED=1" >> "$GITHUB_ENV"

if true; then
  echo nested
fi
"""

[[ci.native_tests]]
id = "macos"
runner = "macos-15"
args = "-p core --locked"
toolchain = "1.85.0"
"#;

#[test]
fn native_tests_render_a_job_per_entry_and_round_trip() {
    let temp = init_package(true);
    fs::write(
        temp.path().join("rust-toolchain.toml"),
        "[toolchain]\nchannel = \"1.90.0\"\n",
    )
    .unwrap();
    fs::write(temp.path().join("simit.toml"), NATIVE_TESTS_CONFIG).unwrap();
    let output = simit()
        .current_dir(temp.path())
        .args(["init", "ci"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let path = temp.path().join(".github/workflows/native-tests.yaml");
    let text = fs::read_to_string(&path).unwrap();
    let yaml: serde_yaml::Value = serde_yaml::from_str(&text).unwrap();
    assert_eq!(yaml["on"]["push"]["branches"][0].as_str(), Some("trunk"));
    assert!(yaml["on"]["pull_request"].is_null());
    assert_eq!(yaml["permissions"]["contents"].as_str(), Some("read"));
    assert!(yaml["concurrency"]["cancel-in-progress"].as_bool().unwrap());
    // One job per entry plus the docs-only gate.
    assert_eq!(yaml["jobs"].as_mapping().unwrap().len(), 3);

    let windows = &yaml["jobs"]["native-test-windows"];
    assert_eq!(windows["runs-on"].as_str(), Some("windows-2025"));
    // 45 + 15 for checkout and toolchain + 15 for the setup step.
    assert_eq!(windows["timeout-minutes"].as_u64(), Some(75));
    assert_eq!(windows["permissions"]["contents"].as_str(), Some("read"));
    let steps = windows["steps"].as_sequence().unwrap();
    assert!(
        steps[0]["uses"]
            .as_str()
            .unwrap()
            .starts_with("actions/checkout@")
    );
    assert!(
        steps[1]["uses"]
            .as_str()
            .unwrap()
            .starts_with("dtolnay/rust-toolchain@")
    );
    // The default toolchain comes from rust-toolchain.toml.
    assert_eq!(steps[1]["with"]["toolchain"].as_str(), Some("1.90.0"));
    // `setup` runs between the toolchain install and the tests, in bash, verbatim.
    assert_eq!(steps[2]["name"].as_str(), Some("Setup windows"));
    assert_eq!(steps[2]["shell"].as_str(), Some("bash"));
    assert_eq!(steps[2]["timeout-minutes"].as_u64(), Some(15));
    assert_eq!(
        steps[2]["run"].as_str(),
        Some("echo \"FETCHED=1\" >> \"$GITHUB_ENV\"\n\nif true; then\n  echo nested\nfi\n")
    );
    assert!(steps[2]["env"].is_null());
    assert_eq!(
        steps[3]["run"].as_str(),
        Some("cargo test --workspace --locked")
    );
    assert_eq!(steps[3]["timeout-minutes"].as_u64(), Some(45));
    assert_eq!(steps[3]["env"]["RUST_BACKTRACE"].as_str(), Some("1"));
    assert_eq!(steps.len(), 4);

    let mac = &yaml["jobs"]["native-test-macos"];
    assert_eq!(
        mac["steps"][1]["with"]["toolchain"].as_str(),
        Some("1.85.0")
    );
    assert_eq!(
        mac["steps"][2]["run"].as_str(),
        Some("cargo test -p core --locked")
    );
    assert_eq!(mac["steps"].as_sequence().unwrap().len(), 3);
    for line in text
        .lines()
        .filter(|line| line.trim_start().starts_with("uses:"))
    {
        let (_, pinned) = line.split_once('@').expect(line);
        assert!(
            pinned.len() > 40 && pinned[..40].bytes().all(|b| b.is_ascii_hexdigit()),
            "{line}"
        );
    }

    // Ordinary CI is untouched; the config round-trips, drift is caught, and
    // removing the config removes the workflow.
    let ci = fs::read_to_string(temp.path().join(".github/workflows/ci.yaml")).unwrap();
    assert!(!ci.contains("native-test"), "{ci}");
    let config = fs::read_to_string(temp.path().join("simit.toml")).unwrap();
    assert!(config.contains("native_tests"), "{config}");
    let check = || {
        simit()
            .current_dir(temp.path())
            .args(["init", "ci", "--check"])
            .output()
            .unwrap()
    };
    assert!(check().status.success());
    fs::write(&path, format!("{text}# drift\n")).unwrap();
    assert!(!check().status.success());
    fs::write(
        temp.path().join("simit.toml"),
        "[ci]\nplatform = \"github\"\nprovider = \"actions\"\nruntime = \"nix\"\n",
    )
    .unwrap();
    assert!(
        simit()
            .current_dir(temp.path())
            .args(["init", "ci"])
            .status()
            .unwrap()
            .success()
    );
    assert!(!path.exists());
}

#[test]
fn native_tests_reject_unsupported_backends_instead_of_ignoring_them() {
    for backend in [
        "platform = \"forgejo\"\nprovider = \"actions\"",
        "platform = \"forgejo\"\nprovider = \"crow\"",
    ] {
        let config =
            NATIVE_TESTS_CONFIG.replace("platform = \"github\"\nprovider = \"actions\"", backend);
        let (_temp, output) = init_target_smokes(&config, &[]);
        assert!(!output.status.success(), "{backend}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("[[ci.native_tests]]"),
            "{backend}: {stderr}"
        );
    }
}

const QUALIFIED_CONFIG: &str = r#"[ci]
platform = "github"
provider = "actions"
runtime = "nix"
qualified_by = "caniko/fleet"

[ci.pages]
repo = "caniko/demo"
canonical_domain = "demo.example.com"
"#;

fn qualified_package(config: &str) -> TempDir {
    let temp = init_package(true);
    fs::write(temp.path().join("simit.toml"), config).unwrap();
    temp
}

#[test]
fn qualified_by_emits_only_publication_workflows_and_round_trips() {
    let temp = qualified_package(QUALIFIED_CONFIG);
    let output = simit()
        .current_dir(temp.path())
        .args(["init", "ci"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let workflows = temp.path().join(".github/workflows");
    let names: Vec<_> = fs::read_dir(&workflows)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(names, ["pages.yaml"]);
    assert_yaml_parses(&read(&workflows.join("pages.yaml")));
    assert!(read(&temp.path().join("simit.toml")).contains("qualified_by = \"caniko/fleet\""));
    let check = simit()
        .current_dir(temp.path())
        .args(["init", "ci", "--check", "--diff"])
        .output()
        .unwrap();
    assert!(
        check.status.success(),
        "{}",
        String::from_utf8_lossy(&check.stderr)
    );
}

#[test]
fn qualified_by_removes_only_simit_owned_qualification_workflows() {
    let temp = qualified_package(QUALIFIED_CONFIG);
    assert!(
        simit()
            .current_dir(temp.path())
            .args(["init", "ci"])
            .status()
            .unwrap()
            .success()
    );
    let workflows = temp.path().join(".github/workflows");
    let generated = workflows.join("ci-foo.yaml");
    let handwritten = workflows.join("ci-handwritten.yaml");
    let qualify = workflows.join("qualify-generator.yaml");
    for path in [&generated, &qualify] {
        fs::write(
            path,
            format!(
                "{}\nname: leftover\n",
                simit::render::ci::GENERATED_WORKFLOW_MARKER
            ),
        )
        .unwrap();
    }
    fs::write(&handwritten, "name: handwritten\n").unwrap();

    let check = simit()
        .current_dir(temp.path())
        .args(["init", "ci", "--check"])
        .output()
        .unwrap();
    assert!(!check.status.success());
    let stderr = String::from_utf8_lossy(&check.stderr);
    assert!(stderr.contains("ci-foo.yaml"), "{stderr}");
    assert!(stderr.contains("qualify-generator.yaml"), "{stderr}");
    assert!(generated.exists());
    assert!(qualify.exists());

    assert!(
        simit()
            .current_dir(temp.path())
            .args(["init", "ci"])
            .status()
            .unwrap()
            .success()
    );
    assert!(!generated.exists());
    assert!(!qualify.exists());
    assert!(handwritten.exists());
    assert!(workflows.join("pages.yaml").exists());
}

#[test]
fn qualified_by_pages_require_flake_and_reject_publisher_flags() {
    let no_flake = TempDir::new().unwrap();
    fs::write(no_flake.path().join("simit.toml"), QUALIFIED_CONFIG).unwrap();
    let output = simit()
        .current_dir(no_flake.path())
        .args(["init", "ci", "--check"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("requires flake.nix"));

    let temp = qualified_package(QUALIFIED_CONFIG);
    let output = simit()
        .current_dir(temp.path())
        .args(["init", "ci", "--with-homebrew"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("--with-homebrew"));
}

#[test]
fn qualified_by_audit_expects_pages_only() {
    let temp = qualified_package(QUALIFIED_CONFIG);
    assert!(
        simit()
            .current_dir(temp.path())
            .args(["init", "ci"])
            .status()
            .unwrap()
            .success()
    );
    let audit = simit::registry::audit_ci(temp.path()).unwrap();
    assert_eq!(audit.status, simit::registry::FeatureStatus::Managed);
    assert_eq!(audit.extra_generated_files.len(), 0);

    fs::write(
        temp.path().join(".github/workflows/qualify-generator.yaml"),
        format!(
            "{}\nname: leftover\n",
            simit::render::ci::GENERATED_WORKFLOW_MARKER
        ),
    )
    .unwrap();
    let audit = simit::registry::audit_ci(temp.path()).unwrap();
    assert_eq!(audit.status, simit::registry::FeatureStatus::Drift);
    assert_eq!(
        audit.extra_generated_files,
        [std::path::PathBuf::from(
            ".github/workflows/qualify-generator.yaml"
        )]
    );
}

#[test]
fn qualified_by_rejects_invalid_slugs_and_conflicting_policy() {
    for (config, expected) in [
        ("[ci]\nqualified_by = \"fleet\"\n", "owner/repo"),
        ("[ci]\nqualified_by = \"a/b/c\"\n", "owner/repo"),
        ("[ci]\nqualified_by = \"caniko/\"\n", "owner/repo"),
        ("[ci]\nqualified_by = \"ca niko/fleet\"\n", "owner/repo"),
        (
            "[ci]\nqualified_by = \"caniko/fleet\"\nnix_builds = [\".#demo\"]\n",
            "nix_builds",
        ),
        (
            "[ci]\nqualified_by = \"caniko/fleet\"\npublish_crates = true\n",
            "publish_crates",
        ),
        (
            "[ci]\nqualified_by = \"caniko/fleet\"\n\n[monorepo]\nsubmodules = true\n",
            "monorepo",
        ),
    ] {
        let temp = qualified_package(config);
        let output = simit()
            .current_dir(temp.path())
            .args(["init", "ci", "--check"])
            .output()
            .unwrap();
        assert!(!output.status.success(), "{config}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(expected), "{config}: {stderr}");
    }
}

#[test]
fn qualified_by_persists_and_links_the_ci_badge_to_the_qualifier() {
    let temp = qualified_package(QUALIFIED_CONFIG);
    fs::write(
        temp.path().join("README.md"),
        "# demo\n\n<!-- simit:badges:start -->\nstale\n<!-- simit:badges:end -->\n",
    )
    .unwrap();
    // Rewriting `[ci]` (here via --with-codeberg-pages) must keep the key.
    for _ in 0..2 {
        let output = simit()
            .current_dir(temp.path())
            .args([
                "init",
                "ci",
                "--pages-repo",
                "caniko/demo",
                "--with-codeberg-pages",
            ])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    assert!(read(&temp.path().join("simit.toml")).contains("qualified_by = \"caniko/fleet\""));
    assert!(
        read(&temp.path().join("README.md")).contains("](https://github.com/caniko/fleet/actions)")
    );
}
