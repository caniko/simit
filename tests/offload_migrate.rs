mod common;

use std::fs;
use std::path::Path;
use std::process::Command;

use simit::commands::offload_migrate::{
    FindingStatus, apply_offload_migration, plan_offload_migration,
};
use tempfile::TempDir;

fn init_git_repo(root: &Path) {
    let run_git = |args: &[&str]| {
        let out = Command::new("git")
            .current_dir(root)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .args(args)
            .output()
            .expect("run git");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run_git(&["init", "-b", "trunk"]);
    run_git(&["config", "user.name", "Simit Test"]);
    run_git(&["config", "user.email", "test@example.com"]);
    run_git(&["config", "commit.gpgsign", "false"]);
}

fn commit_all(root: &Path, message: &str) {
    let run_git = |args: &[&str]| {
        let out = Command::new("git")
            .current_dir(root)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .args(args)
            .output()
            .expect("run git");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run_git(&["add", "-A"]);
    run_git(&["commit", "-m", message]);
}

#[test]
fn offload_migrate_removes_opencode_lsp_and_is_idempotent() {
    let dir = TempDir::new().expect("tempdir");
    init_git_repo(dir.path());
    fs::write(
        dir.path().join(".envrc"),
        r#"strict_env
watch_file flake.nix flake.lock
nix_direnv_disallow_fallback
use flake . --no-update-lock-file
export DATABASE_URL="postgres://localhost/test_db"
watch_file ../nix-opencode-lsp/lib/default.nix
use flake git+https://github.com/caniko/harbor-rs.git#opencode-lsp --override-input nix-opencode-lsp path:../nix-opencode-lsp
"#,
    )
    .expect("write .envrc");
    commit_all(dir.path(), "initial");

    // 1. Report-only default exits 0 without modifying files.
    let report = common::simit()
        .args(["offload", "migrate", "--repo", dir.path().to_str().unwrap()])
        .output()
        .expect("report-only");
    assert!(report.status.success());
    let envrc_before = fs::read_to_string(dir.path().join(".envrc")).expect("read");
    assert!(envrc_before.contains("opencode-lsp"));

    // 2. `--check --diff` exits non-zero and prints digest-bound unified diff.
    let check = common::simit()
        .args([
            "offload",
            "migrate",
            "--check",
            "--diff",
            "--repo",
            dir.path().to_str().unwrap(),
        ])
        .output()
        .expect("check diff");
    assert!(!check.status.success());
    let stdout = String::from_utf8_lossy(&check.stdout);
    assert!(stdout.contains("# digest-bound-hunk path=.envrc before=sha256:"));
    assert!(stdout.contains("-watch_file ../nix-opencode-lsp/lib/default.nix"));
    assert!(stdout.contains("-use flake git+https://github.com/caniko/harbor-rs.git#opencode-lsp"));

    // 3. `--apply` cleans ONLY opencode-lsp while preserving normal use flake, watches, and DB hooks.
    let apply = common::simit()
        .args([
            "offload",
            "migrate",
            "--apply",
            "--repo",
            dir.path().to_str().unwrap(),
        ])
        .output()
        .expect("apply");
    assert!(
        apply.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&apply.stderr)
    );
    let after = fs::read_to_string(dir.path().join(".envrc")).expect("read after");
    assert!(after.contains("strict_env"));
    assert!(after.contains("watch_file flake.nix flake.lock"));
    assert!(after.contains("use flake . --no-update-lock-file"));
    assert!(after.contains("export DATABASE_URL=\"postgres://localhost/test_db\""));
    assert!(!after.contains("nix-opencode-lsp"));
    assert!(!after.contains("#opencode-lsp"));

    // 4. Second pass `--check --diff` has an empty diff and exits 0!
    let second = common::simit()
        .args([
            "offload",
            "migrate",
            "--check",
            "--diff",
            "--repo",
            dir.path().to_str().unwrap(),
        ])
        .output()
        .expect("second pass");
    assert!(
        second.status.success(),
        "second pass stderr: {}",
        String::from_utf8_lossy(&second.stderr)
    );
    assert!(
        String::from_utf8_lossy(&second.stdout).trim().is_empty(),
        "expected empty second-pass diff, got: {}",
        String::from_utf8_lossy(&second.stdout)
    );
}

#[test]
fn offload_migrate_gates_starvation_envrc_and_stale_flake_nix_config_behind_policy_flag() {
    let dir = TempDir::new().expect("tempdir");
    init_git_repo(dir.path());
    fs::write(
        dir.path().join(".envrc"),
        r#"strict_env
watch_file nix/*.nix
nix_direnv_disallow_fallback
NIX_CONFIG="${NIX_CONFIG:-}"$'\nmin-free = 0' use flake . --no-update-lock-file
PATH_add /nix/store/y4kyrkixvskwqyjmpxpprs4iranhlpyc-rust-default-1.96.0/bin
export RUSTC=/nix/store/y4kyrkixvskwqyjmpxpprs4iranhlpyc-rust-default-1.96.0/bin/rustc
export RUSTC_WRAPPER=""
"#,
    )
    .expect("write .envrc");
    fs::write(
        dir.path().join("flake.nix"),
        r#"{
  description = "Regicide-like flake";

  nixConfig = {
    extra-substituters = ["https://attic.candee.baby/harbor-macos-sdk"];
    extra-trusted-public-keys = [
      "harbor-macos-sdk:ci7MNMkHDqdeTS4aKwzDNEJ1175AbpVUypTRjCJoHDk="
    ];
  };

  outputs = _: {};
}
"#,
    )
    .expect("write flake.nix");
    commit_all(dir.path(), "initial");

    // Without --allow-host-policy-retirement: zero edits proposed, policy-gated findings reported.
    let gated_plan = plan_offload_migration(dir.path(), false).expect("gated plan");
    assert!(!gated_plan.has_pending_edits());
    assert!(gated_plan.findings.iter().any(|f| {
        f.rule_id == "envrc.retire-min-free-zero"
            && f.status == FindingStatus::HostPolicyRetirementRequired
    }));
    assert!(gated_plan.findings.iter().any(|f| {
        f.rule_id == "envrc.retire-hardcoded-rust-store"
            && f.status == FindingStatus::HostPolicyRetirementRequired
    }));
    assert!(gated_plan.findings.iter().any(|f| {
        f.rule_id == "flake.retire-stale-nix-config"
            && f.status == FindingStatus::HostPolicyRetirementRequired
    }));

    // With --allow-host-policy-retirement: retires starvation hacks & stale nixConfig cleanly.
    let check = common::simit()
        .args([
            "offload",
            "migrate",
            "--check",
            "--diff",
            "--allow-host-policy-retirement",
            "--repo",
            dir.path().to_str().unwrap(),
        ])
        .output()
        .expect("check with flag");
    assert!(!check.status.success());
    let diff = String::from_utf8_lossy(&check.stdout);
    assert!(diff.contains("+use flake . --no-update-lock-file"));
    assert!(
        diff.contains(
            "-PATH_add /nix/store/y4kyrkixvskwqyjmpxpprs4iranhlpyc-rust-default-1.96.0/bin"
        )
    );
    assert!(diff.contains("-export RUSTC_WRAPPER=\"\""));
    assert!(diff.contains("harbor-macos-sdk:ci7MNMkHDqdeTS4aKwzDNEJ1175AbpVUypTRjCJoHDk="));

    let apply = common::simit()
        .args([
            "offload",
            "migrate",
            "--apply",
            "--allow-host-policy-retirement",
            "--repo",
            dir.path().to_str().unwrap(),
        ])
        .output()
        .expect("apply with flag");
    assert!(
        apply.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&apply.stderr)
    );

    let envrc_after = fs::read_to_string(dir.path().join(".envrc")).expect("envrc after");
    assert!(envrc_after.contains("use flake . --no-update-lock-file"));
    assert!(!envrc_after.contains("min-free = 0"));
    assert!(!envrc_after.contains("rust-default-1.96.0"));
    assert!(!envrc_after.contains("RUSTC_WRAPPER"));

    let flake_after = fs::read_to_string(dir.path().join("flake.nix")).expect("flake after");
    assert!(!flake_after.contains("nixConfig"));
    assert!(!flake_after.contains("harbor-macos-sdk"));
    assert!(flake_after.contains("outputs = _: {};"));

    // Idempotent empty second-pass diff!
    let second = common::simit()
        .args([
            "offload",
            "migrate",
            "--check",
            "--diff",
            "--allow-host-policy-retirement",
            "--repo",
            dir.path().to_str().unwrap(),
        ])
        .output()
        .expect("second pass");
    assert!(second.status.success());
    assert_eq!(String::from_utf8_lossy(&second.stdout).trim(), "");

    // Non-cache nixConfig entries (e.g., abort-on-warn) are never retired!
    let keep_dir = TempDir::new().expect("keep tempdir");
    init_git_repo(keep_dir.path());
    let non_cache_flake = r#"{
  nixConfig = {
    abort-on-warn = true;
    commit-lock-file-summary = "chore: update flake.lock";
  };
  outputs = _: {};
}
"#;
    fs::write(keep_dir.path().join("flake.nix"), non_cache_flake).expect("write");
    commit_all(keep_dir.path(), "initial");
    let keep_plan = plan_offload_migration(keep_dir.path(), true).expect("keep plan");
    assert!(!keep_plan.has_pending_edits());
    assert_eq!(keep_plan.findings.len(), 0);
}

#[test]
fn offload_migrate_deduplicates_cargo_config_losslessly() {
    let dir = TempDir::new().expect("tempdir");
    init_git_repo(dir.path());
    fs::create_dir_all(dir.path().join(".cargo")).expect("mkdir .cargo");
    fs::write(
        dir.path().join(".cargo/config.toml"),
        r#"# Project Cargo config comment preserved

[profile.dev]
debug = "line-tables-only"
split-debuginfo = "unpacked"

[profile.dev.package."*"]
debug = false

[build]
jobs = 8

[target.x86_64-unknown-linux-gnu]
linker = "gcc"
rustflags = [
  "-C",
  "link-arg=-fuse-ld=mold",
  "-C",
  "link-arg=-Wl,-rpath,$ORIGIN",
]

[target.wasm32-unknown-unknown]
rustflags = ["--cfg=web_sys_unstable_apis"]

[target.thumbv7em-none-eabihf]
linker = "flip-link"

[target.x86_64-pc-windows-msvc]
linker = "rust-lld"
rustdocflags = ["-Clinker=rust-lld.exe"]

[alias]
xtask = "run --package xtask --"

[patch.crates-io]
foo = { path = "vendor/foo" }
"#,
    )
    .expect("write .cargo/config.toml");
    commit_all(dir.path(), "initial");

    let apply = common::simit()
        .args([
            "offload",
            "migrate",
            "--apply",
            "--repo",
            dir.path().to_str().unwrap(),
        ])
        .output()
        .expect("apply");
    assert!(
        apply.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&apply.stderr)
    );

    let after = fs::read_to_string(dir.path().join(".cargo/config.toml")).expect("read after");
    // Removed duplicates & clamps:
    assert!(!after.contains("[profile.dev]"));
    assert!(!after.contains("split-debuginfo"));
    assert!(!after.contains("jobs = 8"));
    assert!(!after.contains("linker = \"gcc\""));
    // Preserved semantic rustflags, WASM, Thumb, MSVC, aliases, [patch.crates-io], and comments:
    assert!(after.contains("# Project Cargo config comment preserved"));
    assert!(after.contains("link-arg=-Wl,-rpath,$ORIGIN"));
    assert!(after.contains("[target.wasm32-unknown-unknown]"));
    assert!(after.contains("--cfg=web_sys_unstable_apis"));
    assert!(after.contains("[target.thumbv7em-none-eabihf]"));
    assert!(after.contains("linker = \"flip-link\""));
    assert!(after.contains("[target.x86_64-pc-windows-msvc]"));
    assert!(after.contains("linker = \"rust-lld\""));
    assert!(after.contains("[alias]"));
    assert!(after.contains("xtask = \"run --package xtask --\""));
    assert!(after.contains("[patch.crates-io]"));
    assert!(after.contains("foo = { path = \"vendor/foo\" }"));

    // Second pass is idempotent with empty diff!
    let second = common::simit()
        .args([
            "offload",
            "migrate",
            "--check",
            "--diff",
            "--repo",
            dir.path().to_str().unwrap(),
        ])
        .output()
        .expect("second");
    assert!(second.status.success());
    assert_eq!(String::from_utf8_lossy(&second.stdout).trim(), "");

    // Also check jobs = 2 clamp removal on `.cargo/config` (no .toml extension).
    let dir2 = TempDir::new().expect("tempdir 2");
    init_git_repo(dir2.path());
    fs::create_dir_all(dir2.path().join(".cargo")).expect("mkdir");
    fs::write(dir2.path().join(".cargo/config"), "[build]\njobs = 2\n").expect("write");
    commit_all(dir2.path(), "initial");
    let plan2 = plan_offload_migration(dir2.path(), false).expect("plan2");
    assert_eq!(plan2.edits.len(), 1);
    assert!(
        plan2.edits[0]
            .hunks
            .iter()
            .any(|h| h.rule_id == "cargo-config.remove-build-jobs-clamp")
    );
}

#[test]
fn offload_migrate_flags_complex_shells_refuses_ambiguous_control_flow_and_dirty_trees() {
    // 1. Complex custom shells (use_flake_isolated, --impure, CARGO_HOME, XDG_CACHE_HOME)
    //    are flagged manual-review-required and untouched.
    for (label, envrc) in [
        (
            "use_flake_isolated",
            "strict_env\nuse_flake_isolated() { use flake \"$@\"; }\nuse_flake_isolated .\n",
        ),
        ("impure", "strict_env\nuse flake . --impure\n"),
        (
            "cargo_home",
            "strict_env\nexport CARGO_HOME=\"$PWD/.cargo-home\"\nuse flake .\n",
        ),
        (
            "xdg_cache_home",
            "strict_env\nexport XDG_CACHE_HOME=\"$PWD/.cache\"\nuse flake .\n",
        ),
    ] {
        let dir = TempDir::new().expect("tempdir");
        init_git_repo(dir.path());
        fs::write(dir.path().join(".envrc"), envrc).expect("write");
        commit_all(dir.path(), "initial");

        let plan = plan_offload_migration(dir.path(), true).expect("plan");
        assert!(
            !plan.has_pending_edits(),
            "complex shell {label} must not emit auto-edits"
        );
        assert!(
            plan.findings
                .iter()
                .any(|f| f.status == FindingStatus::ManualReviewRequired),
            "complex shell {label} must emit manual-review-required"
        );
    }

    // 2. Ambiguous shell control flow wrapping opencode-lsp is refused on BOTH --check and --apply.
    let amb_dir = TempDir::new().expect("amb tempdir");
    init_git_repo(amb_dir.path());
    let amb_envrc = r"strict_env
use flake . --no-update-lock-file
if test -f ../nix-opencode-lsp/flake.nix; then
  watch_file ../nix-opencode-lsp/lib/default.nix
  use flake git+https://github.com/caniko/harbor-rs.git#opencode-lsp
fi
";
    fs::write(amb_dir.path().join(".envrc"), amb_envrc).expect("write");
    commit_all(amb_dir.path(), "initial");

    let check_amb = common::simit()
        .args([
            "offload",
            "migrate",
            "--check",
            "--diff",
            "--repo",
            amb_dir.path().to_str().unwrap(),
        ])
        .output()
        .expect("check amb");
    assert!(!check_amb.status.success());
    assert!(String::from_utf8_lossy(&check_amb.stdout).contains("manual-review-required"));

    let apply_amb = common::simit()
        .args([
            "offload",
            "migrate",
            "--apply",
            "--repo",
            amb_dir.path().to_str().unwrap(),
        ])
        .output()
        .expect("apply amb");
    assert!(!apply_amb.status.success());
    assert_eq!(
        fs::read_to_string(amb_dir.path().join(".envrc")).expect("read"),
        amb_envrc
    );

    // 3. Dirty git tree is refused on --apply; digest mismatch is refused on apply_offload_migration.
    let dirty_dir = TempDir::new().expect("dirty tempdir");
    init_git_repo(dirty_dir.path());
    fs::write(
        dirty_dir.path().join(".envrc"),
        "strict_env\nuse flake .\nwatch_file ../nix-opencode-lsp/lib/default.nix\n",
    )
    .expect("write");
    commit_all(dirty_dir.path(), "initial");
    let plan = plan_offload_migration(dirty_dir.path(), false).expect("plan");
    assert!(plan.has_pending_edits());

    // Dirty the working tree before applying.
    fs::write(dirty_dir.path().join("README.md"), "uncommitted\n").expect("dirty file");
    let dirty_apply = common::simit()
        .args([
            "offload",
            "migrate",
            "--apply",
            "--repo",
            dirty_dir.path().to_str().unwrap(),
        ])
        .output()
        .expect("dirty apply");
    assert!(!dirty_apply.status.success());
    assert!(
        String::from_utf8_lossy(&dirty_apply.stderr).contains("dirty git tree"),
        "stderr: {}",
        String::from_utf8_lossy(&dirty_apply.stderr)
    );

    // Clean README, then mutate .envrc and commit so tree is clean but digest mismatches plan!
    fs::remove_file(dirty_dir.path().join("README.md")).expect("rm");
    fs::write(
        dirty_dir.path().join(".envrc"),
        "strict_env\nuse flake .\n# drifted\nwatch_file ../nix-opencode-lsp/lib/default.nix\n",
    )
    .expect("mutate");
    commit_all(dirty_dir.path(), "drift");
    let digest_err = apply_offload_migration(&plan).unwrap_err();
    assert!(
        digest_err.to_string().contains("digest mismatch"),
        "expected digest mismatch error, got: {digest_err:#}"
    );
}

#[test]
fn offload_migrate_prunes_stale_flake_nix_config_while_preserving_other_attrs_and_third_party_caches()
 {
    let dir = TempDir::new().expect("tempdir");
    init_git_repo(dir.path());
    fs::write(
        dir.path().join("flake.nix"),
        r#"{
  description = "Mixed nixConfig fixture";

  nixConfig = {
    abort-on-warn = true;
    extra-substituters = [
      "https://nix-community.cachix.org"
      "https://cache.tartanoglu.com/harbor-macos-sdk"
    ];
    extra-trusted-public-keys = [
      "nix-community.cachix.org-1:mB9FSh9qf2dCimDSUo8Zy7bkq5CX+/rkCWyvRCYg3Fs="
      "harbor-macos-sdk:staleRotatedKey00000000000000000000000000="
    ];
  };

  outputs = _: {};
}
"#,
    )
    .expect("write flake.nix");
    commit_all(dir.path(), "initial");

    let apply = common::simit()
        .args([
            "offload",
            "migrate",
            "--apply",
            "--allow-host-policy-retirement",
            "--repo",
            dir.path().to_str().unwrap(),
        ])
        .output()
        .expect("apply");
    assert!(
        apply.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&apply.stderr)
    );

    let after = fs::read_to_string(dir.path().join("flake.nix")).expect("read flake.nix");
    assert!(after.contains("abort-on-warn = true;"));
    assert!(after.contains("https://nix-community.cachix.org"));
    assert!(after.contains("nix-community.cachix.org-1:"));
    assert!(!after.contains("harbor-macos-sdk"));

    let second = common::simit()
        .args([
            "offload",
            "migrate",
            "--check",
            "--diff",
            "--allow-host-policy-retirement",
            "--repo",
            dir.path().to_str().unwrap(),
        ])
        .output()
        .expect("second pass");
    assert!(second.status.success());
    assert_eq!(String::from_utf8_lossy(&second.stdout).trim(), "");
}

#[test]
fn offload_migrate_handles_compound_lists_non_standalone_nix_config_cfg_linux_and_string_flake_attrs()
 {
    // 1. Compound shell `&&` list wrapping opencode-lsp is refused as ambiguous control flow.
    let list_dir = TempDir::new().expect("tempdir");
    init_git_repo(list_dir.path());
    fs::write(
        list_dir.path().join(".envrc"),
        "test -f ../nix-opencode-lsp/lib/default.nix && watch_file ../nix-opencode-lsp/lib/default.nix\nuse flake .\n",
    )
    .expect("write");
    commit_all(list_dir.path(), "initial");
    let list_plan = plan_offload_migration(list_dir.path(), false).expect("plan");
    assert!(list_plan.has_ambiguous_control_flow());
    assert!(!list_plan.has_pending_edits());

    // 2. Non-standalone inline NIX_CONFIG (containing other settings) is NOT blindly stripped.
    let multi_dir = TempDir::new().expect("tempdir");
    init_git_repo(multi_dir.path());
    fs::write(
        multi_dir.path().join(".envrc"),
        "NIX_CONFIG=\"min-free = 0; extra-experimental-features = flakes\" use flake .\n",
    )
    .expect("write");
    commit_all(multi_dir.path(), "initial");
    let multi_plan = plan_offload_migration(multi_dir.path(), true).expect("plan");
    assert!(!multi_plan.has_pending_edits());

    // 3. `[target.'cfg(target_os = "linux")']` linker is preserved (only exact native triples
    //    are stripped, matching `harbor-rs offload project-config`).
    let cfg_dir = TempDir::new().expect("tempdir");
    init_git_repo(cfg_dir.path());
    fs::create_dir_all(cfg_dir.path().join(".cargo")).expect("mkdir");
    fs::write(
        cfg_dir.path().join(".cargo/config.toml"),
        "[target.'cfg(target_os = \"linux\")']\nlinker = \"gcc\"\n",
    )
    .expect("write");
    commit_all(cfg_dir.path(), "initial");
    let cfg_plan = plan_offload_migration(cfg_dir.path(), false).expect("plan");
    assert!(!cfg_plan.has_pending_edits());

    // 4. Quoted attribute names and string-valued nixConfig attrs in flake.nix are handled.
    let flake_dir = TempDir::new().expect("tempdir");
    init_git_repo(flake_dir.path());
    fs::write(
        flake_dir.path().join("flake.nix"),
        r#"{
  nixConfig = {
    "extra-substituters" = "https://attic.candee.baby/harbor-macos-sdk";
    "extra-trusted-public-keys" = "harbor-macos-sdk:staleKey0000000000000000000000000000000=";
  };
  outputs = _: {};
}
"#,
    )
    .expect("write");
    commit_all(flake_dir.path(), "initial");
    let flake_plan = plan_offload_migration(flake_dir.path(), true).expect("plan");
    assert_eq!(flake_plan.edits.len(), 1);
    assert!(
        !flake_plan.edits[0]
            .after_content
            .contains("harbor-macos-sdk")
    );
    assert!(!flake_plan.edits[0].after_content.contains("nixConfig"));
}
