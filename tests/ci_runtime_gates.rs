use std::fs;
use std::path::Path;

mod common;

fn fixture(runtime: &str, split: bool, all_features: bool) -> tempfile::TempDir {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    fs::create_dir(root.join("src")).unwrap();
    fs::write(root.join("src/lib.rs"), "pub fn example() {}\n").unwrap();
    fs::write(root.join("src/main.rs"), "fn main() {}\n").unwrap();
    fs::write(
        root.join("Cargo.toml"),
        r#"[package]
name = "runtime-gates-fixture"
version = "0.1.0"
edition = "2021"
rust-version = "1.88"
license = "MIT"

[features]
default = []
cli = []

[[bin]]
name = "runtime-gates-fixture"
path = "src/main.rs"
required-features = ["cli"]
"#,
    )
    .unwrap();
    fs::write(root.join("flake.nix"), "{}\n").unwrap();
    let runners = if split {
        "step_runners = { cargo-test = \"ubuntu-22.04\" }\n"
    } else {
        ""
    };
    // GitHub deliberately ignores Forgejo step-runner overrides. Use Forgejo
    // for the split-job fixture so these tests exercise the multi-job renderer.
    let platform = if split { "forgejo" } else { "github" };
    fs::write(
        root.join("simit.toml"),
        format!(
            "[ci]\nplatform = \"{platform}\"\nprovider = \"actions\"\nruntime = \"{runtime}\"\nrunner = \"ubuntu-24.04\"\nall_features = {all_features}\nwith_msrv = true\npublish_crates = true\n{runners}"
        ),
    )
    .unwrap();
    let output = common::simit()
        .current_dir(root)
        .args(["init", "ci", "--platform", platform])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    if split {
        let yaml = fs::read_to_string(root.join(".forgejo/workflows/ci.yaml")).unwrap();
        let document: serde_yaml::Value = serde_yaml::from_str(&yaml).unwrap();
        assert!(document["jobs"].as_mapping().unwrap().len() > 1);
    }
    directory
}

fn commands(root: &Path, name: &str) -> Vec<String> {
    let platform = if root.join(".forgejo").exists() {
        "forgejo"
    } else {
        "github"
    };
    let workflow =
        fs::read_to_string(root.join(format!(".{platform}/workflows/{name}.yaml"))).unwrap();
    let document: serde_yaml::Value = serde_yaml::from_str(&workflow).unwrap();
    document["jobs"]
        .as_mapping()
        .unwrap()
        .values()
        .flat_map(|job| job["steps"].as_sequence().unwrap())
        .filter_map(|step| step["run"].as_str().map(str::to_owned))
        .collect()
}

#[test]
fn dependency_gates_precede_nextest_and_doctests_on_the_same_runner() {
    for runtime in ["cargo", "nix"] {
        for (platform, setup) in [
            ("github", ""),
            ("github", "independent_lanes = true\n"),
            (
                "forgejo",
                "step_runners = { cargo-clippy = 'ubuntu-22.04' }\n",
            ),
        ] {
            let directory = fixture(runtime, false, true);
            let root = directory.path();
            let flake_check = if runtime == "nix" && !setup.starts_with("independent_lanes") {
                "nix_flake_check = true\n"
            } else {
                ""
            };
            fs::write(
                root.join("simit.toml"),
                format!(
                    "[ci]\nplatform = '{platform}'\nruntime = '{runtime}'\nrunner = 'ubuntu-24.04'\nall_features = true\nwith_audit = true\nwith_deny = true\nwith_nextest = true\n{flake_check}{setup}"
                ),
            )
            .unwrap();
            let output = common::simit()
                .current_dir(root)
                .args(["init", "ci", "--platform", platform])
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            let yaml =
                fs::read_to_string(root.join(format!(".{platform}/workflows/ci.yaml"))).unwrap();
            let doc: serde_yaml::Value = serde_yaml::from_str(&yaml).unwrap();
            let jobs = doc["jobs"].as_mapping().unwrap();
            if setup.starts_with("independent_lanes") {
                assert!(doc["jobs"]["rust"].is_mapping(), "{yaml}");
            } else if !setup.is_empty() {
                assert!(jobs.len() > 1, "{yaml}");
            }
            let steps = jobs
                .values()
                .map(|job| job["steps"].as_sequence().unwrap())
                .find(|steps| steps.iter().any(|step| step["name"] == "Test all features"))
                .unwrap();
            let position = |name| steps.iter().position(|step| step["name"] == name).unwrap();
            for name in ["Audit dependencies", "Deny dependency policy"] {
                assert!(position(name) < position("Test all features"), "{yaml}");
                if !flake_check.is_empty() {
                    assert!(position(name) < position("Check flake"), "{yaml}");
                }
            }
            for (name, flags) in [
                ("Doctests", "--all-features"),
                ("Doctests no default features", "--no-default-features"),
            ] {
                assert!(
                    steps[position(name)]["run"]
                        .as_str()
                        .unwrap()
                        .ends_with(&format!("cargo test --doc {flags}")),
                    "{yaml}"
                );
            }
        }
    }
}

#[test]
fn split_runner_slow_jobs_depend_on_quality_job() {
    let directory = fixture("cargo", false, true);
    let root = directory.path();
    let output = common::simit()
        .current_dir(root)
        .args([
            "init",
            "ci",
            "--platform",
            "forgejo",
            "--runtime",
            "cargo",
            "--runner",
            "codeberg-small",
            "--granular",
            "--with-audit",
            "--with-deny",
        ])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let yaml = fs::read_to_string(root.join(".forgejo/workflows/ci.yaml")).unwrap();
    let doc: serde_yaml::Value = serde_yaml::from_str(&yaml).unwrap();
    assert!(doc["jobs"]["codeberg-small"]["needs"].is_null(), "{yaml}");
    assert_eq!(
        doc["jobs"]["codeberg-medium"]["needs"],
        serde_yaml::Value::Sequence(vec![serde_yaml::Value::String("codeberg-small".to_owned())]),
        "{yaml}"
    );

    // Quality on a dedicated runner gates the default test job without a cycle.
    let split_dir = fixture("cargo", false, true);
    let split_root = split_dir.path();
    fs::write(
        split_root.join("simit.toml"),
        "[ci]\nplatform = 'forgejo'\nruntime = 'cargo'\nrunner = 'atlas'\nwith_audit = true\nwith_deny = true\nstep_runners = { quality-tools = 'quality' }\n",
    )
    .unwrap();
    let output = common::simit()
        .current_dir(split_root)
        .args(["init", "ci", "--platform", "forgejo"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let yaml = fs::read_to_string(split_root.join(".forgejo/workflows/ci.yaml")).unwrap();
    let doc: serde_yaml::Value = serde_yaml::from_str(&yaml).unwrap();
    assert!(doc["jobs"]["quality"]["needs"].is_null(), "{yaml}");
    assert_eq!(
        doc["jobs"]["atlas"]["needs"],
        serde_yaml::Value::Sequence(vec![serde_yaml::Value::String("quality".to_owned())]),
        "{yaml}"
    );
}

#[test]
#[cfg(unix)]
fn early_audit_rejects_stale_lockfile_and_resolves_missing_lockfile() {
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;

    let directory = fixture("cargo", false, false);
    let root = directory.path();
    fs::write(
        root.join("simit.toml"),
        "[ci]\nplatform = 'github'\nruntime = 'cargo'\nrunner = 'ubuntu-24.04'\nwith_audit = true\n",
    )
    .unwrap();
    let output = common::simit()
        .current_dir(root)
        .args(["init", "ci", "--platform", "github"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let yaml = fs::read_to_string(root.join(".github/workflows/ci.yaml")).unwrap();
    let doc: serde_yaml::Value = serde_yaml::from_str(&yaml).unwrap();
    let audit_run = doc["jobs"]["test"]["steps"]
        .as_sequence()
        .unwrap()
        .iter()
        .find(|step| step["name"] == "Audit dependencies")
        .unwrap()["run"]
        .as_str()
        .unwrap()
        .to_owned();

    // Generate an initial lockfile, then add a path dependency without updating Cargo.lock.
    let status = Command::new("cargo")
        .current_dir(root)
        .args(["generate-lockfile", "--offline"])
        .status()
        .unwrap();
    assert!(status.success());
    let original_lock = fs::read_to_string(root.join("Cargo.lock")).unwrap();
    fs::create_dir_all(root.join("helper/src")).unwrap();
    fs::write(root.join("helper/src/lib.rs"), "pub fn added() {}\n").unwrap();
    fs::write(
        root.join("helper/Cargo.toml"),
        "[package]\nname = \"helper\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    let mut manifest = fs::read_to_string(root.join("Cargo.toml")).unwrap();
    manifest.push_str("\n[dependencies]\nhelper = { path = \"helper\" }\n");
    fs::write(root.join("Cargo.toml"), manifest).unwrap();
    fs::write(root.join("Cargo.lock"), &original_lock).unwrap();

    let stub_bin = root.join("stub-bin");
    fs::create_dir(&stub_bin).unwrap();
    let audit_log = root.join("audit.log");
    let stub = stub_bin.join("cargo-audit");
    fs::write(
        &stub,
        "#!/bin/sh\ngrep -Fq 'name = \"helper\"' Cargo.lock && printf 'audited-helper\\n' > \"$AUDIT_LOG\"\n",
    )
    .unwrap();
    fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).unwrap();
    let path = std::env::join_paths(
        std::iter::once(stub_bin).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();

    let run_audit = || {
        Command::new("sh")
            .current_dir(root)
            .args(["-eu", "-c", &audit_run])
            .env("PATH", &path)
            .env("CARGO_NET_OFFLINE", "true")
            .env("AUDIT_LOG", &audit_log)
            .output()
            .unwrap()
    };

    // Stale Cargo.lock must fail before auditing.
    let stale = run_audit();
    assert!(!stale.status.success(), "{stale:?}");
    assert!(!audit_log.exists());

    // Missing Cargo.lock resolves all workspace/path dependencies before auditing.
    fs::remove_file(root.join("Cargo.lock")).unwrap();
    let missing = run_audit();
    assert!(missing.status.success(), "{missing:?}");
    assert_eq!(fs::read_to_string(&audit_log).unwrap(), "audited-helper\n");

    // Up-to-date Cargo.lock passes cleanly under --locked.
    fs::remove_file(&audit_log).unwrap();
    let current = run_audit();
    assert!(current.status.success(), "{current:?}");
    assert_eq!(fs::read_to_string(&audit_log).unwrap(), "audited-helper\n");
}

#[test]
fn nix_ci_and_publisher_cover_cli_library_and_the_declared_compiler() {
    for split in [false, true] {
        let directory = fixture("nix", split, true);
        for name in ["ci", "publish-crate"] {
            let runs = commands(directory.path(), name);
            for command in [
                "nix develop -c cargo test --all-features",
                "nix develop -c cargo test --no-default-features",
                "nix develop -c cargo clippy --all-targets --all-features -- --deny warnings",
                "nix develop -c cargo clippy --all-targets --no-default-features -- --deny warnings",
            ] {
                assert!(
                    runs.iter().any(|run| run == command),
                    "{name}, split={split}: missing {command}: {runs:?}"
                );
            }
            let msrv = runs
                .iter()
                .find(|run| run.contains("nix develop .#msrv"))
                .expect("MSRV must select its dedicated shell");
            assert!(
                msrv.contains("rustc --version"),
                "MSRV must verify the compiler identity: {msrv}"
            );
            assert!(
                msrv.contains("1.88.0"),
                "MSRV must use Cargo's minimum version: {msrv}"
            );
            assert!(
                msrv.contains("cargo check --all-targets --all-features"),
                "MSRV must compile the optional CLI: {msrv}"
            );
            assert!(
                !runs
                    .iter()
                    .any(|run| run == "nix develop -c cargo check --all-targets")
            );
        }
    }
}

#[test]
fn cargo_split_jobs_keep_feature_and_msrv_selection() {
    let directory = fixture("cargo", true, true);
    let runs = commands(directory.path(), "ci");
    assert!(runs.iter().any(|run| run == "cargo test --all-features"));
    assert!(
        runs.iter()
            .any(|run| run == "cargo test --no-default-features")
    );
    assert!(
        runs.iter()
            .any(|run| run.contains("cargo +1.88 check --all-targets --all-features"))
    );
    assert!(
        runs.iter()
            .any(|run| run.contains("rustup toolchain install 1.88 --profile minimal"))
    );
}

#[test]
fn nix_jobs_do_not_duplicate_empty_default_feature_checks() {
    let directory = fixture("nix", false, false);
    for name in ["ci", "publish-crate"] {
        let runs = commands(directory.path(), name);
        assert!(runs.iter().any(|run| run == "nix develop -c cargo test"));
        assert!(!runs.iter().any(|run| run.contains("--no-default-features")));
        assert!(!runs.iter().any(|run| run.contains("--all-features")));
    }
}

#[test]
#[cfg(unix)]
fn nix_format_gate_supports_legacy_shells_and_propagates_formatter_failures() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::process::Command;

    for split in [false, true] {
        let directory = fixture("nix", split, false);
        let root = directory.path();
        let gate = commands(root, "ci")
            .into_iter()
            .find(|run| run.contains("formatter_expr="))
            .unwrap();
        let bin = root.join("bin");
        fs::create_dir(&bin).unwrap();
        symlink("/bin/sh", bin.join("sh")).unwrap();
        let wrapper = root.join("formatter");
        fs::create_dir_all(wrapper.join("bin")).unwrap();
        let wrapper_bin = wrapper.join("bin/treefmt");
        fs::write(&wrapper_bin, "#!/bin/sh\nprintf 'project-treefmt %s\\n' \"$*\" > \"$FORMAT_LOG\"\nexit \"$FORMAT_STATUS\"\n").unwrap();
        fs::set_permissions(&wrapper_bin, fs::Permissions::from_mode(0o755)).unwrap();
        for (name, script) in [
            (
                "nix",
                "#!/bin/sh\ncase \"$1\" in\n eval) case \"$*\" in *mainProgram*) printf treefmt;; *) printf '%s' \"$FORMAT_WRAPPER\";; esac; exit \"$EVAL_STATUS\" ;;\n build) printf '%s' \"$FORMAT_WRAPPER\";;\n develop) printf 'nix-develop\\n'; shift 2; exec \"$@\";;\n *) exit 98;;\nesac\n",
            ),
            (
                "cargo",
                "#!/bin/sh\nprintf 'cargo %s\\n' \"$*\" > \"$FORMAT_LOG\"\nexit \"$FORMAT_STATUS\"\n",
            ),
            (
                "treefmt",
                "#!/bin/sh\nprintf 'treefmt %s\\n' \"$*\" > \"$FORMAT_LOG\"\nexit \"$FORMAT_STATUS\"\n",
            ),
        ] {
            let file = bin.join(name);
            fs::write(&file, script).unwrap();
            fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();
        }
        for (project_wrapper, treefmt, status, expected) in [
            (true, true, 0, "project-treefmt --ci\n"),
            (true, true, 17, "project-treefmt --ci\n"),
            (false, true, 0, "treefmt --ci\n"),
            (false, true, 17, "treefmt --ci\n"),
            (false, false, 0, "cargo fmt --all -- --check\n"),
            (false, false, 17, "cargo fmt --all -- --check\n"),
        ] {
            if !treefmt && bin.join("treefmt").exists() {
                fs::remove_file(bin.join("treefmt")).unwrap();
            }
            let log = root.join("format.log");
            let output = Command::new("sh")
                .current_dir(root)
                .args(["-c", &gate])
                .env("PATH", &bin)
                .env("FORMAT_LOG", &log)
                .env("FORMAT_STATUS", status.to_string())
                .env("EVAL_STATUS", "0")
                .env(
                    "FORMAT_WRAPPER",
                    if project_wrapper {
                        wrapper.as_os_str()
                    } else {
                        std::ffi::OsStr::new("")
                    },
                )
                .output()
                .unwrap();
            assert_eq!(
                output.status.code(),
                Some(status),
                "split={split}, treefmt={treefmt}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(fs::read_to_string(&log).unwrap(), expected);
            assert_eq!(
                output.stdout.as_slice(),
                if project_wrapper {
                    &b""[..]
                } else {
                    b"nix-develop\n"
                }
            );
        }
        let log = root.join("eval-failure.log");
        let output = Command::new("sh")
            .current_dir(root)
            .args(["-c", &gate])
            .env("PATH", &bin)
            .env("FORMAT_WRAPPER", "")
            .env("FORMAT_LOG", &log)
            .env("FORMAT_STATUS", "0")
            .env("EVAL_STATUS", "23")
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(23));
        assert!(output.stdout.is_empty());
        assert!(
            !log.exists(),
            "evaluation errors must not silently select Cargo formatting"
        );
    }
}

#[test]
#[cfg(unix)]
fn nix_format_gate_runs_custom_flake_formatters_and_rejects_worktree_mutation() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::process::Command;

    for (split, crow_format) in [
        (false, None),
        (true, None),
        (false, Some("yaml")),
        (false, Some("jsonnet")),
    ] {
        let directory = fixture("nix", split, false);
        let root = directory.path();
        let bin = root.join("bin");
        fs::create_dir(&bin).unwrap();
        symlink("/bin/sh", bin.join("sh")).unwrap();
        for tool in ["git", "mktemp", "rm"] {
            let located = Command::new("sh")
                .args(["-c", &format!("command -v {tool}")])
                .output()
                .unwrap();
            assert!(located.status.success(), "{tool}: {located:?}");
            symlink(
                String::from_utf8(located.stdout).unwrap().trim(),
                bin.join(tool),
            )
            .unwrap();
        }
        // Snapshot state must be external and cleaned on success or failure.
        let snapshots = tempfile::tempdir().unwrap();
        let wrapper = root.join("formatter");
        fs::create_dir_all(wrapper.join("bin")).unwrap();
        let custom = wrapper.join("bin/crossbow-fmt");
        fs::write(&custom, "#!/bin/sh\nprintf 'crossbow-fmt %s\\n' \"$*\" > \"$FORMAT_LOG\"\n[ \"$#\" -eq 0 ] || exit 97\ncase \"$FORMAT_MUTATION\" in tracked) printf 'changed\\n' >> src/lib.rs;; staged) printf 'changed\\n' >> src/lib.rs; git add src/lib.rs;; untracked) printf 'new\\n' > new-output.txt;; existing-untracked) printf 'changed\\n' >> setup-output.txt;; esac\nexit \"$FORMAT_STATUS\"\n").unwrap();
        fs::set_permissions(&custom, fs::Permissions::from_mode(0o755)).unwrap();
        let nix = bin.join("nix");
        fs::write(&nix, "#!/bin/sh\ncase \"$1\" in\n eval) case \"$*\" in *mainProgram*) printf '%s' \"$FORMAT_PROGRAM\";; *) printf '%s' \"$FORMAT_WRAPPER\";; esac;;\n build) printf '%s' \"$FORMAT_WRAPPER\";;\n develop) echo 'unexpected nix develop' >&2; exit 96;;\n *) exit 98;;\nesac\n").unwrap();
        fs::set_permissions(&nix, fs::Permissions::from_mode(0o755)).unwrap();
        // No treefmt or Cargo fallback exists: a declared custom formatter
        // must run, and a missing exported executable must fail explicitly.
        let gate = if let Some(format) = crow_format {
            let generated = common::simit()
                .current_dir(root)
                .args([
                    "init",
                    "ci",
                    "--platform",
                    "forgejo",
                    "--ci-provider",
                    "crow",
                    "--crow-format",
                    format,
                    "--runner",
                    "crow-agent",
                ])
                .output()
                .unwrap();
            assert!(generated.status.success(), "{generated:?}");
            let file = fs::read_to_string(root.join(format!(".crow/build.{format}"))).unwrap();
            let document: serde_yaml::Value = if format == "jsonnet" {
                serde_yaml::from_str(file.split_once('\n').unwrap().1).unwrap()
            } else {
                serde_yaml::from_str(&file).unwrap()
            };
            let command = document["steps"]
                .as_sequence()
                .unwrap()
                .iter()
                .flat_map(|step| step["commands"].as_sequence().unwrap())
                .filter_map(serde_yaml::Value::as_str)
                .find(|command| command.contains("formatter_program="))
                .expect("Crow CI must expose its format gate");
            // The pipeline preprocessor consumes $$ as one literal dollar.
            // No shell/Nix dollar may reach its variable-expression parser.
            let mut expanded = String::new();
            let mut characters = command.chars();
            while let Some(character) = characters.next() {
                if character == '$' {
                    assert_eq!(
                        characters.next(),
                        Some('$'),
                        "unescaped Crow interpolation: {command}"
                    );
                }
                expanded.push(character);
            }
            assert!(expanded.contains(r"\${builtins.currentSystem}"));
            expanded
        } else {
            commands(root, "ci")
                .into_iter()
                .find(|run| run.contains("formatter_program="))
                .expect("ordinary CI must expose its format gate")
        };
        assert!(
            Command::new("git")
                .args(["init", "--quiet"])
                .current_dir(root)
                .status()
                .unwrap()
                .success()
        );
        // Operator Git templates need not create info/ in disposable fixtures.
        fs::create_dir_all(root.join(".git/info")).unwrap();
        fs::write(
            root.join(".git/info/exclude"),
            "/bin/\n/formatter/\n/format.log\n",
        )
        .unwrap();
        assert!(
            Command::new("git")
                .args(["add", "."])
                .current_dir(root)
                .status()
                .unwrap()
                .success()
        );
        // extra_setup runs before the format gate. Its unchanged outputs are
        // the formatter's baseline, including both untracked and tracked data.
        let setup_source = "pub fn example() {}\n// generated by setup\n";
        fs::write(root.join("src/lib.rs"), setup_source).unwrap();
        fs::write(root.join("setup-output.txt"), "setup input\n").unwrap();
        fs::write(root.join("staged-setup.txt"), "staged setup input\n").unwrap();
        assert!(
            Command::new("git")
                .args(["add", "staged-setup.txt"])
                .current_dir(root)
                .status()
                .unwrap()
                .success()
        );
        for (program, status, mutation, expected_status) in [
            ("crossbow-fmt", 0, "", 0),
            ("crossbow-fmt", 17, "", 17),
            ("missing-formatter", 0, "", 1),
            ("crossbow-fmt", 0, "tracked", 1),
            ("crossbow-fmt", 0, "staged", 1),
            ("crossbow-fmt", 0, "untracked", 1),
            ("crossbow-fmt", 0, "existing-untracked", 1),
        ] {
            let log = root.join("format.log");
            let _ = fs::remove_file(&log);
            let index_before = Command::new("git")
                .args(["write-tree"])
                .current_dir(root)
                .output()
                .unwrap();
            assert!(index_before.status.success(), "{index_before:?}");
            let output = Command::new("sh")
                .args(["-c", &gate])
                .current_dir(root)
                .env("PATH", &bin)
                .env("FORMAT_WRAPPER", &wrapper)
                .env("FORMAT_PROGRAM", program)
                .env("FORMAT_LOG", &log)
                .env("FORMAT_STATUS", status.to_string())
                .env("FORMAT_MUTATION", mutation)
                .env("TMPDIR", snapshots.path())
                .output()
                .unwrap();
            assert_eq!(
                output.status.code(),
                Some(expected_status),
                "split={split}, crow_format={crow_format:?}: {output:?}"
            );
            assert_eq!(fs::read_dir(snapshots.path()).unwrap().count(), 0);
            if program == "crossbow-fmt" {
                assert_eq!(fs::read_to_string(log).unwrap(), "crossbow-fmt \n");
            } else {
                assert!(!log.exists());
                assert!(
                    String::from_utf8_lossy(&output.stderr)
                        .contains("Declared flake formatter executable is missing")
                );
            }
            if expected_status == 0 {
                let index_after = Command::new("git")
                    .args(["write-tree"])
                    .current_dir(root)
                    .output()
                    .unwrap();
                assert!(index_after.status.success(), "{index_after:?}");
                assert_eq!(index_before.stdout, index_after.stdout);
                assert_eq!(
                    fs::read_to_string(root.join("src/lib.rs")).unwrap(),
                    setup_source
                );
                assert_eq!(
                    fs::read_to_string(root.join("setup-output.txt")).unwrap(),
                    "setup input\n"
                );
                assert_eq!(
                    fs::read_to_string(root.join("staged-setup.txt")).unwrap(),
                    "staged setup input\n"
                );
            }
            fs::write(root.join("src/lib.rs"), "pub fn example() {}\n").unwrap();
            assert!(
                Command::new("git")
                    .args(["add", "src/lib.rs"])
                    .current_dir(root)
                    .status()
                    .unwrap()
                    .success()
            );
            fs::write(root.join("src/lib.rs"), setup_source).unwrap();
            fs::write(root.join("setup-output.txt"), "setup input\n").unwrap();
            let _ = fs::remove_file(root.join("new-output.txt"));
        }
    }
}

#[test]
#[cfg(unix)]
fn github_nix_input_transport_works_without_a_runner_ssh_key() {
    use std::process::Command;

    let directory = fixture("nix", false, false);
    let config_path = directory.path().join("simit.toml");
    let mut project_config = fs::read_to_string(&config_path).unwrap();
    project_config.push_str(
        "\n[release.github]\nrepo = \"example/runtime-gates-fixture\"\n\n[release.artifacts]\nversion_attr = \"demo\"\n",
    );
    fs::write(&config_path, project_config).unwrap();
    let release = common::simit()
        .current_dir(directory.path())
        .args(["init", "release", "--platform", "github"])
        .output()
        .unwrap();
    assert!(
        release.status.success(),
        "{}",
        String::from_utf8_lossy(&release.stderr)
    );
    let release_yaml =
        fs::read_to_string(directory.path().join(".github/workflows/release.yml")).unwrap();
    let release_doc: serde_yaml::Value = serde_yaml::from_str(&release_yaml).unwrap();
    let release_transport = release_doc["jobs"]["release"]["steps"]
        .as_sequence()
        .unwrap()
        .iter()
        .find_map(|step| step["run"].as_str().filter(|run| run.contains("insteadOf")))
        .expect(
            "Release jobs evaluating a flake version must normalize GitHub SSH input transport",
        );
    let setup = commands(directory.path(), "ci")
        .into_iter()
        .find(|run| run.contains("insteadOf"))
        .expect("GitHub Nix jobs must normalize GitHub SSH input transport");
    let config = directory.path().join("git-fixture-config");
    assert!(
        Command::new("sh")
            .args(["-c", &setup])
            .env("GIT_CONFIG_GLOBAL", &config)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .status()
            .unwrap()
            .success()
    );
    assert!(
        Command::new("sh")
            .args(["-c", release_transport])
            .env("GIT_CONFIG_GLOBAL", &config)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .status()
            .unwrap()
            .success()
    );
    for (url, expected) in [
        (
            "ssh://git@github.com/caniko/harbor-rs.git",
            "https://github.com/caniko/harbor-rs.git",
        ),
        (
            "git@github.com:caniko/harbor-rs.git",
            "https://github.com/caniko/harbor-rs.git",
        ),
        (
            "ssh://git@codefloe.com/caniko/example-lib.git",
            "ssh://git@codefloe.com/caniko/example-lib.git",
        ),
    ] {
        let result = Command::new("git")
            .args(["ls-remote", "--get-url", url])
            .env("GIT_CONFIG_GLOBAL", &config)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert!(result.status.success());
        assert_eq!(String::from_utf8(result.stdout).unwrap().trim(), expected);
    }
}

#[test]
fn existing_generated_msrv_shell_migrates_before_wiring_shortcuts() {
    let directory = fixture("nix", false, true);
    fs::remove_file(directory.path().join("flake.nix")).unwrap();
    let run = |arguments: &[&str]| {
        common::simit()
            .current_dir(directory.path())
            .args(arguments)
            .output()
            .unwrap()
    };
    assert!(run(&["init", "flake", "--scope", "full"]).status.success());
    let path = directory.path().join("flake.nix");
    let modern = fs::read_to_string(&path).unwrap();
    let legacy = modern.replace("toolchainFile = ./rust-toolchain-msrv.toml;", "toolchainFile = builtins.toFile \"rust-toolchain-msrv.toml\" ''\n            [toolchain]\n            channel = \"1.88.0\"\n            profile = \"minimal\"\n          '';" );
    assert_ne!(legacy, modern);
    fs::write(&path, &legacy).unwrap();
    let output = run(&["init", "flake", "--scope", "full", "--check", "--diff"]);
    assert!(
        !output.status.success(),
        "legacy shell must fail full parity even with valid hooks and a current manifest"
    );
    assert_eq!(fs::read_to_string(&path).unwrap(), legacy);
    assert!(
        run(&["init", "flake", "--scope", "hooks-only"])
            .status
            .success()
    );
    assert_eq!(fs::read_to_string(&path).unwrap(), legacy);
    assert!(run(&["init", "flake", "--scope", "full"]).status.success());
    assert_eq!(fs::read_to_string(&path).unwrap(), modern);
    assert!(
        run(&["init", "flake", "--scope", "full", "--check"])
            .status
            .success()
    );
    assert!(run(&["init", "flake", "--scope", "full"]).status.success());
    assert_eq!(fs::read_to_string(&path).unwrap(), modern);
    let unknown = legacy.replace(
        "profile = \"minimal\"",
        "profile = \"minimal\"\n            components = [\"clippy\"]",
    );
    fs::write(&path, &unknown).unwrap();
    let output = run(&["init", "flake", "--scope", "full"]);
    assert!(
        !output.status.success(),
        "unrecognized toolchain content must not be overwritten"
    );
    assert_eq!(fs::read_to_string(&path).unwrap(), unknown);
}

#[test]
fn generated_flakes_supply_a_native_msrv_shell_for_both_build_modes() {
    for cross in [false, true] {
        let directory = fixture("nix", false, true);
        fs::remove_file(directory.path().join("flake.nix")).unwrap();
        let mut command = common::simit();
        command
            .current_dir(directory.path())
            .args(["init", "flake", "--scope", "full"]);
        if cross {
            command.args(["--cross", "--target", "native"]);
        }
        let output = command.output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let flake = fs::read_to_string(directory.path().join("flake.nix")).unwrap();
        assert!(flake.contains("msrv ="), "cross={cross}: {flake}");
        assert!(
            flake.contains("toolchainFile = ./rust-toolchain-msrv.toml;"),
            "cross={cross}: {flake}"
        );
        assert!(!flake.contains("builtins.toFile \"rust-toolchain-msrv.toml\""));
        let manifest = fs::read_to_string(directory.path().join("rust-toolchain-msrv.toml"))
            .expect(
                "MSRV manifest must be a generated source asset, readable in no-build evaluation",
            );
        let manifest = manifest.parse::<toml_edit::DocumentMut>().unwrap();
        assert_eq!(manifest["toolchain"]["channel"].as_str(), Some("1.88.0"));
        assert_eq!(manifest["toolchain"]["profile"].as_str(), Some("minimal"));
        assert!(flake.contains("CARGO_ENCODED_RUSTFLAGS = \"\""));
        assert!(flake.contains("RUSTFLAGS = \"\""));
        let mut check = common::simit();
        check
            .current_dir(directory.path())
            .args(["init", "flake", "--scope", "full", "--check"]);
        if cross {
            check.args(["--cross", "--target", "native"]);
        }
        let output = check.output().unwrap();
        assert!(output.status.success(), "{output:?}");
        fs::write(
            directory.path().join("rust-toolchain-msrv.toml"),
            "[toolchain]\nchannel = \"1.99.0\"\nprofile = \"minimal\"\n",
        )
        .unwrap();
        let output = check.output().unwrap();
        assert!(
            !output.status.success(),
            "stale MSRV assets must fail parity"
        );
        assert!(String::from_utf8_lossy(&output.stderr).contains("rust-toolchain-msrv.toml"));

        let owned_manifest =
            fs::read_to_string(directory.path().join("rust-toolchain-msrv.toml")).unwrap();
        let output = common::simit()
            .current_dir(directory.path())
            .args(["init", "flake", "--scope", "hooks-only"])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(
            fs::read_to_string(directory.path().join("rust-toolchain-msrv.toml")).unwrap(),
            owned_manifest,
            "hooks-only must preserve project-owned toolchain assets"
        );
    }
}

#[test]
#[cfg(unix)]
fn msrv_gate_rejects_a_wrong_compiler_before_running_cargo() {
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;

    let directory = fixture("nix", false, true);
    let root = directory.path();
    let nix = root.join("nix");
    fs::write(&nix, "#!/bin/sh\ncase \"$4\" in\n  rustc) echo \"rustc $FAKE_VERSION (fixture)\" ;;\n  cargo) touch \"$CARGO_MARKER\" ;;\n  *) exit 2 ;;\nesac\n").unwrap();
    fs::set_permissions(&nix, fs::Permissions::from_mode(0o755)).unwrap();
    let path = std::env::join_paths(
        std::iter::once(root.to_owned())
            .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    for name in ["ci", "publish-crate"] {
        let runs = commands(root, name);
        let msrv = runs
            .iter()
            .find(|run| run.contains("nix develop .#msrv"))
            .unwrap();
        for (version, success) in [("1.96.0", false), ("1.88.0", true)] {
            let marker = root.join(format!("{name}-{version}"));
            let output = Command::new("sh")
                .args(["-c", msrv])
                .env("PATH", &path)
                .env("FAKE_VERSION", version)
                .env("CARGO_MARKER", &marker)
                .output()
                .unwrap();
            assert_eq!(
                output.status.success(),
                success,
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(
                marker.exists(),
                success,
                "must only compile with the declared MSRV"
            );
        }
    }
}

#[test]
fn nix_nextest_gates_use_executable_tool_probes_and_feature_selection() {
    let directory = fixture("nix", true, true);
    let output = common::simit()
        .current_dir(directory.path())
        .args(["init", "ci", "--platform", "forgejo", "--with-nextest"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    for name in ["ci", "publish-crate"] {
        let runs = commands(directory.path(), name);
        assert!(
            runs.iter()
                .any(|run| run == "nix develop -c cargo-nextest --version")
        );
        assert!(
            runs.iter()
                .any(|run| run == "nix develop -c cargo nextest run --all-features")
        );
        assert!(
            runs.iter()
                .any(|run| run == "nix develop -c cargo nextest run --no-default-features")
        );
    }
}
