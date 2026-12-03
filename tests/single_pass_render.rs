use std::fs;
use std::process::Command;

use tempfile::TempDir;

mod common;

fn init_package() -> TempDir {
    let temp = TempDir::new().expect("tempdir");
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
    .expect("Cargo.toml");
    fs::create_dir(root.join("src")).expect("src");
    fs::write(root.join("src/main.rs"), "fn main() {}\n").expect("main.rs");
    temp
}

#[test]
fn crow_single_pass_combined_and_uncombined_avoid_masking_and_fail_closed() {
    for combine in [true, false] {
        let temp = init_package();
        let root = temp.path();
        fs::write(
            root.join("simit.toml"),
            format!(
                r#"[ci]
provider = "crow"
platform = "forgejo"
runtime = "cargo"
single_pass = true
format_all_rust_files = true
format_excludes = ["vendor/**"]
local_gate = true
local_gate_steps = [
  {{ name = "First failing check", run = "echo first-err >&2; exit 1" }},
  {{ name = "Passing check", run = "echo middle-ok" }},
  {{ name = "Second failing check", run = "echo second-err >&2; exit 2" }},
]

[ci.crow]
combine_steps = {combine}
"#
            ),
        )
        .expect("simit.toml");

        let output = common::simit()
            .current_dir(root)
            .args(["init", "ci"])
            .output()
            .expect("simit init ci");
        assert!(
            output.status.success(),
            "simit init ci failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );

        let build = fs::read_to_string(root.join(".crow/build.yaml")).expect("build.yaml");
        assert!(build.contains("--no-fail-fast"), "{build}");
        assert!(!build.contains("cat \"$$out\"; fi; exit 1;"), "{build}");
        assert!(build.contains("failed=1;"), "{build}");
        if combine {
            assert!(build.contains("Single-Pass CI Accounting"), "{build}");
            assert!(build.contains("FAIL-CLOSED:"), "{build}");
        } else {
            assert!(build.contains("failure"), "{build}");
        }

        // Verify scripts/ci-local.sh defaults to keep_going=1 and runs all steps.
        let local_script = root.join("scripts/ci-local.sh");
        let content = fs::read_to_string(&local_script).expect("ci-local.sh");
        assert!(content.contains("keep_going=1"), "{content}");
        let run = Command::new("bash")
            .arg(&local_script)
            .env("SIMIT_LOCAL_ONLY", "check")
            .output()
            .expect("run ci-local.sh");
        assert!(!run.status.success(), "must fail closed when steps fail");
        let stdout = String::from_utf8_lossy(&run.stdout);
        let stderr = String::from_utf8_lossy(&run.stderr);
        assert!(stdout.contains("middle-ok"), "stdout={stdout}");
        assert!(stderr.contains("First failing check"), "stderr={stderr}");
        assert!(stderr.contains("Second failing check"), "stderr={stderr}");
        assert!(stderr.contains("2 step(s) failed"), "stderr={stderr}");
    }
}

#[test]
fn github_actions_single_pass_fans_out_and_emits_terminal_ci_report_job() {
    let temp = init_package();
    let root = temp.path();
    fs::write(
        root.join("simit.toml"),
        r#"[ci]
provider = "actions"
platform = "github"
runtime = "cargo"
single_pass = true
local_gate = true
"#,
    )
    .expect("simit.toml");

    let output = common::simit()
        .current_dir(root)
        .args(["init", "ci"])
        .output()
        .expect("simit init ci");
    assert!(
        output.status.success(),
        "simit init ci failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let ci_yaml = fs::read_to_string(root.join(".github/workflows/ci.yaml")).expect("ci.yaml");
    assert!(ci_yaml.contains("  ci-report:\n"), "{ci_yaml}");
    assert!(ci_yaml.contains("needs: [changes, test]"), "{ci_yaml}");
    assert!(ci_yaml.contains("if: always()"), "{ci_yaml}");
    assert!(ci_yaml.contains("toJSON(needs)"), "{ci_yaml}");
    assert!(ci_yaml.contains("SIMIT_CODE_CHANGED"), "{ci_yaml}");
    assert!(ci_yaml.contains("continue-on-error: true"), "{ci_yaml}");
    assert!(ci_yaml.contains("Finalize single-pass steps"), "{ci_yaml}");
    assert!(ci_yaml.contains("--no-fail-fast"), "{ci_yaml}");

    let local_sh = fs::read_to_string(root.join("scripts/ci-local.sh")).expect("ci-local.sh");
    assert!(!local_sh.contains("SIMIT_NEEDS_JSON"), "{local_sh}");
    assert!(
        !local_sh.contains("Finalize single-pass steps"),
        "{local_sh}"
    );
}
