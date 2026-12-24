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
    fs::write(
        dir.path().join("flake.nix"),
        r#"{
  inputs.harbor.url = "git+https://github.com/caniko/harbor.git?submodules=1";
  outputs = { harbor, ... }: {
    devShells.x86_64-linux.default = harbor.lib.rust.mkDevShell { };
  };
}
"#,
    )
    .expect("write harbor flake.nix");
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
    let shadowed = dir2.path().join(".cargo/config.toml");
    fs::write(&shadowed, "[build]\njobs = 8\n").unwrap();
    commit_all(dir2.path(), "initial");
    let plan2_no_flag = plan_offload_migration(dir2.path(), false).expect("plan2 no flag");
    assert!(!plan2_no_flag.has_pending_edits());
    assert!(
        plan2_no_flag
            .findings
            .iter()
            .any(|f| f.status == FindingStatus::HostPolicyRetirementRequired)
    );
    let plan2 = plan_offload_migration(dir2.path(), true).expect("plan2");
    assert_eq!(plan2.edits.len(), 1);
    assert!(
        plan2.edits[0]
            .hunks
            .iter()
            .any(|h| h.rule_id == "cargo-config.remove-build-jobs-clamp")
    );
    apply_offload_migration(&plan2).unwrap();
    assert_eq!(fs::read_to_string(shadowed).unwrap(), "[build]\njobs = 8\n");
    assert_eq!(
        plan_offload_migration(dir2.path(), true)
            .unwrap()
            .render_diff(),
        ""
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
        "strict_env\nuse flake .\nwatch_file ../nix-opencode-lsp/lib/default.nix\nuse flake git+https://github.com/caniko/harbor-rs.git#opencode-lsp\n",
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
        "strict_env\nuse flake .\n# drifted\nwatch_file ../nix-opencode-lsp/lib/default.nix\nuse flake git+https://github.com/caniko/harbor-rs.git#opencode-lsp\n",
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

#[test]
fn offload_migrate_scope4_review_regressions() {
    // 1. Repository boundary escape: tracked symlink `.cargo -> ../other/.cargo` is refused.
    #[cfg(unix)]
    {
        let outer = TempDir::new().expect("outer tempdir");
        let other_cargo = outer.path().join("other/.cargo");
        fs::create_dir_all(&other_cargo).expect("mkdir other/.cargo");
        let external_cfg = other_cargo.join("config.toml");
        let external_orig = "[build]\njobs = 2\n";
        fs::write(&external_cfg, external_orig).expect("write external cargo config");

        let repo = outer.path().join("repo");
        fs::create_dir_all(&repo).expect("mkdir repo");
        init_git_repo(&repo);
        std::os::unix::fs::symlink("../other/.cargo", repo.join(".cargo")).expect("symlink");
        commit_all(&repo, "initial symlink");

        let plan = plan_offload_migration(&repo, true).expect("plan symlink repo");
        assert!(!plan.has_pending_edits());
        assert!(
            plan.findings
                .iter()
                .any(|f| f.rule_id == "offload.symlink-boundary")
        );
        let apply = common::simit()
            .args([
                "offload",
                "migrate",
                "--apply",
                "--allow-host-policy-retirement",
                "--repo",
                repo.to_str().unwrap(),
            ])
            .output()
            .expect("apply symlink repo");
        assert!(!apply.status.success());
        assert_eq!(
            fs::read_to_string(&external_cfg).expect("read external"),
            external_orig
        );
    }

    // 2. Cargo replacements are verified against Harbor config and host policy:
    //    (a) standalone repo without Harbor or --allow-host-policy-retirement keeps all settings.
    let standalone = TempDir::new().expect("standalone");
    init_git_repo(standalone.path());
    fs::create_dir_all(standalone.path().join(".cargo")).expect("mkdir");
    let standalone_cfg = "[profile.dev]\ndebug = \"line-tables-only\"\nsplit-debuginfo = \"unpacked\"\n\n[build]\njobs = 2\n\n[target.x86_64-unknown-linux-gnu]\nlinker = \"gcc\"\n";
    fs::write(standalone.path().join(".cargo/config.toml"), standalone_cfg).expect("write");
    commit_all(standalone.path(), "initial");
    let standalone_plan = plan_offload_migration(standalone.path(), false).expect("plan");
    assert!(
        !standalone_plan.has_pending_edits(),
        "standalone repo must not lose Cargo settings without verified replacement"
    );

    //    (b) Harbor flake explicitly disabling dev-profile opts and mold linker preserves both.
    let disabled_harbor = TempDir::new().expect("disabled harbor");
    init_git_repo(disabled_harbor.path());
    fs::write(
        disabled_harbor.path().join("flake.nix"),
        r#"{
  inputs.harbor.url = "git+https://github.com/caniko/harbor.git?submodules=1";
  outputs = { harbor, ... }: {
    devShells.x86_64-linux.default = harbor.lib.rust.mkDevShell {
      cargoConfigArgs = {
        enableDevProfileOpts = false;
        enableMold = false;
      };
    };
  };
}
"#,
    )
    .expect("write disabled harbor flake");
    fs::create_dir_all(disabled_harbor.path().join(".cargo")).expect("mkdir");
    fs::write(
        disabled_harbor.path().join(".cargo/config.toml"),
        standalone_cfg,
    )
    .expect("write");
    commit_all(disabled_harbor.path(), "initial");
    let disabled_plan = plan_offload_migration(disabled_harbor.path(), false).expect("plan");
    assert!(!disabled_plan.has_pending_edits());

    //    (c) Harbor flake with `enableMold = null` keeps x86_64 gcc linker (moldFor is false)
    //        while removing aarch64 gcc linker (moldFor is true).
    let null_mold = TempDir::new().expect("null mold");
    init_git_repo(null_mold.path());
    fs::write(
        null_mold.path().join("flake.nix"),
        r#"{
  inputs.harbor.url = "git+https://github.com/caniko/harbor.git?submodules=1";
  outputs = { harbor, ... }: {
    devShells.x86_64-linux.default = harbor.lib.rust.mkDevShell {
      cargoConfigArgs = { enableMold = null; };
    };
  };
}
"#,
    )
    .expect("write null mold flake");
    fs::create_dir_all(null_mold.path().join(".cargo")).expect("mkdir");
    fs::write(
        null_mold.path().join(".cargo/config.toml"),
        "[target.x86_64-unknown-linux-gnu]\nlinker = \"gcc\"\n\n[target.aarch64-unknown-linux-gnu]\nlinker = \"gcc\"\n",
    )
    .expect("write");
    commit_all(null_mold.path(), "initial");
    let null_mold_plan = plan_offload_migration(null_mold.path(), false).expect("plan");
    assert_eq!(null_mold_plan.edits.len(), 1);
    assert!(
        null_mold_plan.edits[0]
            .after_content
            .contains("x86_64-unknown-linux-gnu")
    );
    assert!(
        !null_mold_plan.edits[0]
            .after_content
            .contains("aarch64-unknown-linux-gnu")
    );

    // 3. Complex-shell detection must NOT bypass mandatory control-flow refusal across files.
    let combo = TempDir::new().expect("combo");
    init_git_repo(combo.path());
    fs::write(
        combo.path().join(".envrc"),
        "export CARGO_HOME=\"$PWD/.cargo\"\nif test -f flake.nix; then use flake .; fi\n",
    )
    .expect("write .envrc");
    fs::create_dir_all(combo.path().join(".cargo")).expect("mkdir");
    let combo_cargo = "[build]\njobs = 2\n";
    fs::write(combo.path().join(".cargo/config.toml"), combo_cargo).expect("write cargo");
    commit_all(combo.path(), "initial");
    let combo_plan = plan_offload_migration(combo.path(), true).expect("combo plan");
    assert!(combo_plan.has_ambiguous_control_flow());
    let combo_apply = common::simit()
        .args([
            "offload",
            "migrate",
            "--apply",
            "--allow-host-policy-retirement",
            "--repo",
            combo.path().to_str().unwrap(),
        ])
        .output()
        .expect("combo apply");
    assert!(!combo_apply.status.success());
    assert_eq!(
        fs::read_to_string(combo.path().join(".cargo/config.toml")).expect("read cargo"),
        combo_cargo
    );

    // 4. Inline comment mentioning harbor-rs#opencode-lsp must NOT delete `use flake .`.
    let comment_dir = TempDir::new().expect("comment dir");
    init_git_repo(comment_dir.path());
    let comment_envrc = "strict_env\nuse flake . # replaces harbor-rs#opencode-lsp\n";
    fs::write(comment_dir.path().join(".envrc"), comment_envrc).expect("write");
    commit_all(comment_dir.path(), "initial");
    let comment_plan = plan_offload_migration(comment_dir.path(), true).expect("plan");
    assert!(!comment_plan.has_pending_edits());

    // 5. Rust-store PATH retirement preserves unrelated PATH entries such as `$PWD/tools`.
    let path_dir = TempDir::new().expect("path dir");
    init_git_repo(path_dir.path());
    fs::write(
        path_dir.path().join(".envrc"),
        "strict_env\nexport PATH=\"$PWD/tools:/nix/store/y4kyrkixvskwqyjmpxpprs4iranhlpyc-rust-default-1.96.0/bin:$PATH\"\nuse flake .\n",
    )
    .expect("write");
    commit_all(path_dir.path(), "initial");
    let path_plan = plan_offload_migration(path_dir.path(), true).expect("plan");
    assert_eq!(path_plan.edits.len(), 1);
    assert_eq!(
        path_plan.edits[0].after_content,
        "strict_env\nexport PATH=\"$PWD/tools:$PATH\"\nuse flake .\n"
    );

    // 6. Nonredundant modde-rs-style watch_file paired with --override-input is preserved.
    let modde_dir = TempDir::new().expect("modde dir");
    init_git_repo(modde_dir.path());
    let modde_envrc = "watch_file ../nix-opencode-lsp/lib/default.nix\nuse flake . --override-input harbor-rs/nix-opencode-lsp path:../nix-opencode-lsp\n";
    fs::write(modde_dir.path().join(".envrc"), modde_envrc).expect("write");
    commit_all(modde_dir.path(), "initial");
    let modde_plan = plan_offload_migration(modde_dir.path(), true).expect("plan");
    assert!(!modde_plan.has_pending_edits());

    // 7. Current authoritative harbor-macos-sdk key is NOT flagged stale.
    let current_sdk_dir = TempDir::new().expect("current sdk");
    init_git_repo(current_sdk_dir.path());
    fs::write(
        current_sdk_dir.path().join("flake.nix"),
        r#"{
  nixConfig = {
    extra-substituters = ["https://attic.candee.baby/harbor-macos-sdk"];
    extra-trusted-public-keys = ["harbor-macos-sdk:MLRX9qZASKwDh48UWON67cvYxfEbqvjfIZQmGwt1v1E="];
  };
  outputs = _: {};
}
"#,
    )
    .expect("write current sdk flake");
    commit_all(current_sdk_dir.path(), "initial");
    let current_sdk_plan = plan_offload_migration(current_sdk_dir.path(), true).expect("plan");
    assert!(!current_sdk_plan.has_pending_edits());
    assert_eq!(current_sdk_plan.findings.len(), 0);

    // 8. Dotted `nixConfig.extra-substituters` / `nixConfig.extra-trusted-public-keys`
    //    with rotated stale key IS detected and retired under --allow-host-policy-retirement.
    let dotted_dir = TempDir::new().expect("dotted nixConfig");
    init_git_repo(dotted_dir.path());
    fs::write(
        dotted_dir.path().join("flake.nix"),
        r#"{
  nixConfig.extra-substituters = ["https://attic.candee.baby/harbor-macos-sdk"];
  nixConfig.extra-trusted-public-keys = ["harbor-macos-sdk:ci7MNMkHDqdeTS4aKwzDNEJ1175AbpVUypTRjCJoHDk="];
  outputs = _: {};
}
"#,
    )
    .expect("write dotted flake");
    commit_all(dotted_dir.path(), "initial");
    let dotted_report = plan_offload_migration(dotted_dir.path(), false).expect("report");
    assert!(!dotted_report.has_pending_edits());
    assert_eq!(dotted_report.findings.len(), 2);
    let dotted_retire = plan_offload_migration(dotted_dir.path(), true).expect("retire");
    assert_eq!(dotted_retire.edits.len(), 1);
    assert!(
        !dotted_retire.edits[0]
            .after_content
            .contains("harbor-macos-sdk")
    );
    assert!(!dotted_retire.edits[0].after_content.contains("nixConfig"));

    // 9. Documented CLI flag combination `--check --diff --apply` is accepted by Clap.
    let cli_dir = TempDir::new().expect("cli flags");
    init_git_repo(cli_dir.path());
    fs::write(
        cli_dir.path().join(".envrc"),
        "strict_env\nuse flake .\nwatch_file ../nix-opencode-lsp/lib/default.nix\nuse flake git+https://github.com/caniko/harbor-rs.git#opencode-lsp\n",
    )
    .expect("write");
    commit_all(cli_dir.path(), "initial");
    let combined = common::simit()
        .args([
            "offload",
            "migrate",
            "--check",
            "--diff",
            "--apply",
            "--repo",
            cli_dir.path().to_str().unwrap(),
        ])
        .output()
        .expect("combined flags");
    assert!(
        combined.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&combined.stderr)
    );
    let cli_after = fs::read_to_string(cli_dir.path().join(".envrc")).expect("read");
    assert!(!cli_after.contains("opencode-lsp"));
}

#[cfg(unix)]
#[test]
fn offload_migrate_accepts_canonicalized_harbor_projection_via_symlinked_repo_path() {
    use sha2::{Digest, Sha256};
    use std::os::unix::fs::{PermissionsExt, symlink};

    let parent = TempDir::new().expect("temp parent");
    let real_repo = parent.path().join("real-repo");
    fs::create_dir(&real_repo).expect("mkdir real");
    init_git_repo(&real_repo);
    fs::create_dir_all(real_repo.join(".cargo")).expect("mkdir .cargo");
    let cargo_cfg = "[build]\njobs = 2\n";
    fs::write(real_repo.join(".cargo/config.toml"), cargo_cfg).expect("write config");
    commit_all(&real_repo, "initial");

    let link_repo = parent.path().join("link-repo");
    symlink(&real_repo, &link_repo).expect("symlink repo");

    let canonical_root = fs::canonicalize(&real_repo).expect("canonicalize");
    let digest = format!("{:x}", Sha256::digest(cargo_cfg.as_bytes()));
    let bin_dir = parent.path().join("bin");
    fs::create_dir(&bin_dir).expect("mkdir bin");
    let fake_harbor = bin_dir.join("harbor-rs");
    let report = serde_json::json!({
        "schemaVersion": 1,
        "workspaceRoot": canonical_root,
        "workingDir": canonical_root,
        "eligibleForRemote": true,
        "projectCargoHomeOverride": null,
        "files": [{
            "relPath": ".cargo/config.toml",
            "originalDigest": digest,
        }],
        "removedKeys": [{
            "file": ".cargo/config.toml",
            "key": "build.jobs",
        }],
    });
    fs::write(
        &fake_harbor,
        format!("#!/bin/sh\nprintf '%s\\n' '{report}'\n"),
    )
    .expect("write fake harbor-rs");
    fs::set_permissions(&fake_harbor, fs::Permissions::from_mode(0o755)).expect("chmod");

    let orig_path = std::env::var_os("PATH").unwrap_or_default();
    let mut paths = vec![bin_dir];
    paths.extend(std::env::split_paths(&orig_path));
    let joined_path = std::env::join_paths(paths).expect("join PATH");

    let out = common::simit()
        .env("PATH", joined_path)
        .args([
            "offload",
            "migrate",
            "--check",
            "--diff",
            "--allow-host-policy-retirement",
            "--repo",
            link_repo.to_str().unwrap(),
        ])
        .output()
        .expect("run simit offload migrate via symlinked path");
    assert!(
        !out.status.success(),
        "expected --check to report pending edit, stdout: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("pending hygiene updates"),
        "unexpected stderr: {stderr}"
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("-jobs = 2"), "stdout: {stdout}");
}

#[test]
fn offload_migrate_requires_explicit_local_shell_when_envrc_exists() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    init_git_repo(root);
    fs::write(
        root.join("flake.nix"),
        r#"{
  inputs.harbor-rs.url = "github:caniko/harbor-rs";
  outputs = { harbor-rs, ... }: {
    devShells.x86_64-linux.default = harbor-rs.lib.mkDevShell {};
  };
}"#,
    )
    .unwrap();
    fs::create_dir(root.join(".cargo")).unwrap();
    let config = root.join(".cargo/config.toml");
    let settings = "[profile.dev]\ndebug = 'line-tables-only'\n\n[target.x86_64-unknown-linux-gnu]\nlinker = 'gcc'\n";
    fs::write(&config, settings).unwrap();
    for envrc in [
        "use nix\n",
        "use_flake_isolated .#ci\n",
        "# use flake .\n",
        "use flake .\nuse nix\n",
        "use flake .#$SHELL_NAME\n",
    ] {
        fs::write(root.join(".envrc"), envrc).unwrap();
        commit_all(root, "select an unverified environment");
        let plan = plan_offload_migration(root, false).unwrap();
        assert!(plan.has_manual_review(), "{envrc}");
        apply_offload_migration(&plan).unwrap();
        assert_eq!(fs::read_to_string(&config).unwrap(), settings, "{envrc}");
    }

    fs::write(root.join(".envrc"), "strict_env\nuse flake .\n").unwrap();
    commit_all(root, "select the local Harbor shell");
    let plan = plan_offload_migration(root, false).unwrap();
    apply_offload_migration(&plan).unwrap();
    assert!(fs::read_to_string(&config).unwrap().trim().is_empty());
}

#[test]
fn migration_only_removes_cargo_settings_replaced_by_the_selected_toolchain() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    init_git_repo(root);
    fs::create_dir(root.join(".cargo")).unwrap();
    let config = root.join(".cargo/config.toml");
    let settings = "[profile.dev]\ndebug = 'line-tables-only'\n\n[target.x86_64-unknown-linux-gnu]\nlinker = 'gcc'\n";
    let check = |args: &str, shell: &str, keep_profile: bool, keep_linker: bool| {
        fs::write(
            root.join("flake.nix"),
            format!(
                "{{
  outputs = inputs@{{ harbor, ... }}: let
    disabled = (false);
    enabled = let flag = true; in flag;
    tc = harbor.lib.rust.mkToolchain {{ {args} }};
  in {{
    devShells.x86_64-linux.default = {shell};
  }};
}}"
            ),
        )
        .unwrap();
        fs::write(&config, settings).unwrap();
        commit_all(root, "select Harbor options");
        let plan = plan_offload_migration(root, false).unwrap();
        apply_offload_migration(&plan).unwrap();
        let after = fs::read_to_string(&config).unwrap();
        let case = format!("{args} / {shell}");
        assert_eq!(after.contains("line-tables-only"), keep_profile, "{case}");
        assert_eq!(after.contains("linker = 'gcc'"), keep_linker, "{case}");
        assert_eq!(
            plan.has_manual_review(),
            keep_profile || keep_linker,
            "{case}"
        );
    };

    for (args, keep_profile, keep_linker) in [
        (
            "cargoConfigArgs.enableDevProfileOpts = (false);",
            true,
            false,
        ),
        ("cargoConfigArgs.enableMold = disabled;", false, true),
        ("cargoConfigArgs.enableMold = (null);", false, true),
        (
            "cargoConfigArgs.enableDevProfileOpts = inputs.flag;",
            true,
            false,
        ),
        ("cargoConfigArgs.enableMold = !inputs.flag;", false, true),
        ("cargoConfigArgs = inputs.options;", true, true),
        (
            "cargoConfigArgs = { inherit (inputs) enableMold; };",
            false,
            true,
        ),
        (
            "cargoConfigArgs = let true = false; in { enableMold = true; };",
            false,
            true,
        ),
        (
            "cargoConfigArgs = { enableDevProfileOpts = enabled; enableMold = (true); };",
            false,
            false,
        ),
    ] {
        check(args, "tc.craneLib.devShell {}", keep_profile, keep_linker);
    }

    for (shell, keep_profile, keep_linker) in [
        (
            "{ cargoConfigArgs.enableDevProfileOpts = (false); }",
            true,
            false,
        ),
        ("{ inherit (tc) craneLib; }", false, true),
        ("{ craneLib = tc.craneLib; }", false, true),
        ("{ cargoConfig = inputs.config; }", true, true),
        ("inputs.shellArgs", true, true),
        ("{}", false, false),
    ] {
        check(
            "cargoConfigArgs.enableMold = (false);",
            &format!("harbor.lib.rust.mkDevShell {shell}"),
            keep_profile,
            keep_linker,
        );
    }
}

#[test]
fn offload_migrate_preserves_envrc_literals_and_requires_active_harbor_shell_for_cargo_dedup() {
    // 1. Heredoc bodies, multiline quoted values, and single-line string arguments containing
    //    directive-like text must NEVER be rewritten as executable statements.
    let lit_dir = TempDir::new().expect("lit tempdir");
    init_git_repo(lit_dir.path());
    let lit_envrc = r#"strict_env
cat <<'EOF' > /tmp/sample.envrc
watch_file ../nix-opencode-lsp/lib/default.nix
use flake github:caniko/harbor-rs#opencode-lsp
NIX_CONFIG="min-free = 0"
PATH_add /nix/store/y4kyrkixvskwqyjmpxpprs4iranhlpyc-rust-default-1.96.0/bin
export RUSTC_WRAPPER=""
EOF
export DOC="example:
use flake github:caniko/harbor-rs#opencode-lsp
"
MSG='
use flake github:caniko/harbor-rs#opencode-lsp
'
echo "run use flake github:caniko/harbor-rs#opencode-lsp"
export NOTE="run use flake github:caniko/harbor-rs#opencode-lsp"
use flake .
"#;
    fs::write(lit_dir.path().join(".envrc"), lit_envrc).expect("write literal .envrc");
    commit_all(lit_dir.path(), "initial");
    let lit_plan = plan_offload_migration(lit_dir.path(), true).expect("plan literals");
    assert!(
        !lit_plan.has_pending_edits(),
        "literal heredocs and quoted values must not emit edits, diff:\n{}",
        lit_plan.render_diff()
    );
    assert!(
        lit_plan.findings.is_empty(),
        "unexpected findings: {:?}",
        lit_plan.findings
    );

    // When a real executable directive sits beside heredoc/quoted literals, ONLY the executable
    // statement is removed while every literal line stays intact.
    let mixed_dir = TempDir::new().expect("mixed tempdir");
    init_git_repo(mixed_dir.path());
    let mixed_envrc =
        format!("{lit_envrc}use flake git+https://github.com/caniko/harbor-rs.git#opencode-lsp\n");
    fs::write(mixed_dir.path().join(".envrc"), &mixed_envrc).expect("write mixed .envrc");
    commit_all(mixed_dir.path(), "initial");
    let mixed_plan = plan_offload_migration(mixed_dir.path(), true).expect("plan mixed");
    assert_eq!(mixed_plan.edits.len(), 1);
    assert_eq!(mixed_plan.edits[0].after_content, lit_envrc);

    // 2. Unused `inputs.harbor-rs`, package-only `mkToolchain`, plain `pkgs.mkShell`,
    //    non-selected Harbor shells, and `rsHarborCargoConfig = false` must NOT delete
    //    project Cargo debug or linker settings when `harbor-rs` CLI is absent.
    let sample_cargo = "[profile.dev]\ndebug = \"line-tables-only\"\nsplit-debuginfo = \"unpacked\"\n\n[target.x86_64-unknown-linux-gnu]\nlinker = \"gcc\"\n";
    for (label, flake_nix, envrc) in [
        (
            "unused_harbor_rs_input",
            r#"{
  inputs.harbor-rs.url = "github:caniko/harbor-rs";
  outputs = _: {};
}
"#,
            None,
        ),
        (
            "unused_harbor_rs_param_only",
            r#"{
  inputs.harbor-rs.url = "github:caniko/harbor-rs";
  outputs = { harbor-rs, ... }: {};
}
"#,
            None,
        ),
        (
            "package_only_mk_toolchain",
            r#"{
  inputs.harbor-rs.url = "github:caniko/harbor-rs";
  outputs = { nixpkgs, harbor-rs, ... }: let
    pkgs = nixpkgs.legacyPackages.x86_64-linux;
    tc = harbor-rs.lib.mkToolchain { inherit pkgs; };
  in {
    packages.x86_64-linux.default = tc.craneLib.buildPackage { src = ./.; };
  };
}
"#,
            None,
        ),
        (
            "plain_mk_shell_with_toolchain_pkg",
            r#"{
  inputs.harbor-rs.url = "github:caniko/harbor-rs";
  outputs = { nixpkgs, harbor-rs, ... }: let
    pkgs = nixpkgs.legacyPackages.x86_64-linux;
    tc = harbor-rs.lib.mkToolchain { inherit pkgs; };
  in {
    devShells.x86_64-linux.default = pkgs.mkShell {
      packages = [ tc.rustToolchain ];
    };
  };
}
"#,
            None,
        ),
        (
            "harbor_only_in_non_default_shell",
            r#"{
  inputs.harbor-rs.url = "github:caniko/harbor-rs";
  outputs = { nixpkgs, harbor-rs, ... }: let
    pkgs = nixpkgs.legacyPackages.x86_64-linux;
  in {
    devShells.x86_64-linux = {
      default = pkgs.mkShell { };
      ci = harbor-rs.lib.mkDevShell { inherit pkgs; };
    };
  };
}
"#,
            Some("use flake .\n"),
        ),
        (
            "envrc_selects_plain_non_default_shell",
            r#"{
  inputs.harbor-rs.url = "github:caniko/harbor-rs";
  outputs = { nixpkgs, harbor-rs, ... }: let
    pkgs = nixpkgs.legacyPackages.x86_64-linux;
  in {
    devShells.x86_64-linux = {
      default = harbor-rs.lib.mkDevShell { inherit pkgs; };
      minimal = pkgs.mkShell { };
    };
  };
}
"#,
            Some("use flake .#minimal\n"),
        ),
        (
            "inactive_branch",
            r#"{
  inputs.harbor-rs.url = "github:caniko/harbor-rs";
  outputs = { harbor-rs, pkgs, ... }: {
    devShells.x86_64-linux.default = if false then harbor-rs.lib.mkDevShell {} else pkgs.mkShell {};
  };
}"#,
            None,
        ),
        (
            "unused_nested_constructor",
            r#"{
  inputs.harbor-rs.url = "github:caniko/harbor-rs";
  outputs = { harbor-rs, pkgs, ... }: {
    devShells.x86_64-linux.default = let unused = harbor-rs.lib.mkDevShell {}; in pkgs.mkShell {};
  };
}"#,
            None,
        ),
        (
            "unrelated_toolchain",
            r#"{
  inputs.harbor-rs.url = "github:caniko/harbor-rs";
  outputs = { harbor-rs, other, ... }: let
    unused = harbor-rs.lib.mkToolchain {};
  in { devShells.x86_64-linux.default = other.craneLib.devShell {}; };
}"#,
            None,
        ),
        (
            "unused_outputs_binding",
            r#"{
  inputs.harbor-rs.url = "github:caniko/harbor-rs";
  outputs = { harbor-rs, ... }: let
    unused.devShells.x86_64-linux.default = harbor-rs.lib.mkDevShell {};
  in {};
}"#,
            None,
        ),
        (
            "local_lsp_shell_overrides_harbor",
            r#"{
  inputs.harbor-rs.url = "github:caniko/harbor-rs";
  outputs = { harbor-rs, pkgs, ... }: {
    devShells.x86_64-linux.default = harbor-rs.lib.mkDevShell {};
    devShells.x86_64-linux.opencode-lsp-dev = pkgs.mkShell {};
  };
}"#,
            Some("use flake .#opencode-lsp-dev --override-input harbor-rs path:../harbor-rs\n"),
        ),
        (
            "inherited_override",
            r#"{
  inputs.harbor-rs.url = "github:caniko/harbor-rs";
  outputs = { harbor-rs, other, ... }: {
    devShells.x86_64-linux = { default = harbor-rs.lib.mkDevShell {}; } // { inherit (other) default; };
  };
}"#,
            None,
        ),
        (
            "shadowed_shell_alias",
            r#"{
  inputs.harbor-rs.url = "github:caniko/harbor-rs";
  outputs = { harbor-rs, other, ... }: let
    shell = harbor-rs.lib.mkDevShell {};
  in { devShells.x86_64-linux.default = let inherit (other) shell; in shell; };
}"#,
            None,
        ),
        (
            "crane_dev_shell_with_cargo_config_disabled",
            r#"{
  inputs.harbor-rs.url = "github:caniko/harbor-rs";
  outputs = { nixpkgs, harbor-rs, ... }: let
    pkgs = nixpkgs.legacyPackages.x86_64-linux;
    tc = harbor-rs.lib.mkToolchain { inherit pkgs; };
  in {
    devShells.x86_64-linux.default = tc.craneLib.devShell {
      rsHarborCargoConfig = false;
    };
  };
}
"#,
            None,
        ),
    ] {
        let dir = TempDir::new().expect("tempdir");
        init_git_repo(dir.path());
        fs::write(dir.path().join("flake.nix"), flake_nix).expect("write flake.nix");
        if let Some(envrc_body) = envrc {
            fs::write(dir.path().join(".envrc"), envrc_body).expect("write .envrc");
        }
        fs::create_dir_all(dir.path().join(".cargo")).expect("mkdir .cargo");
        fs::write(dir.path().join(".cargo/config.toml"), sample_cargo).expect("write cargo");
        commit_all(dir.path(), "initial");

        let plan = plan_offload_migration(dir.path(), false).expect("plan");
        assert!(
            !plan.has_pending_edits(),
            "{label} must not delete Cargo settings without verified Harbor devShell replacement, diff:\n{}",
            plan.render_diff()
        );
        assert!(
            plan.findings
                .iter()
                .any(|f| f.status == FindingStatus::ManualReviewRequired),
            "{label} should flag unverified Cargo settings for manual review"
        );
    }

    // Positive controls: active Harbor `craneLib.devShell` (from `mkToolchain`) and nested
    // `devShells = { x86_64-linux = { default = harbor-rs.lib.mkDevShell { }; }; }` DO
    // verify replacement and deduplicate both `[profile.dev]` and `linker = "gcc"`.
    for (label, flake_nix) in [
        (
            "mk_toolchain_crane_dev_shell",
            r#"{
  inputs.harbor-rs.url = "github:caniko/harbor-rs";
  outputs = { nixpkgs, harbor-rs, ... }: let
    pkgs = nixpkgs.legacyPackages.x86_64-linux;
    tc = harbor-rs.lib.mkToolchain { inherit pkgs; };
  in {
    devShells.x86_64-linux.default = tc.craneLib.devShell { };
  };
}
"#,
        ),
        (
            "active_let_alias",
            r#"{
  inputs.harbor-rs.url = "github:caniko/harbor-rs";
  outputs = inputs@{ ... }: let
    shell = inputs.harbor-rs.lib.mkDevShell {};
  in { devShells.x86_64-linux.default = shell; };
}"#,
        ),
        (
            "nested_system_attrset_mk_dev_shell",
            r#"{
  inputs.harbor-rs.url = "github:caniko/harbor-rs";
  outputs = { nixpkgs, harbor-rs, ... }: {
    devShells = {
      x86_64-linux = {
        default = harbor-rs.lib.mkDevShell { pkgs = nixpkgs.legacyPackages.x86_64-linux; };
      };
    };
  };
}
"#,
        ),
    ] {
        let dir = TempDir::new().expect("tempdir");
        init_git_repo(dir.path());
        fs::write(dir.path().join("flake.nix"), flake_nix).expect("write flake.nix");
        fs::create_dir_all(dir.path().join(".cargo")).expect("mkdir .cargo");
        fs::write(dir.path().join(".cargo/config.toml"), sample_cargo).expect("write cargo");
        commit_all(dir.path(), "initial");

        let plan = plan_offload_migration(dir.path(), false).expect("plan");
        assert_eq!(
            plan.edits.len(),
            1,
            "{label} should verify active Harbor replacement and emit Cargo config dedup"
        );
        assert!(!plan.edits[0].after_content.contains("line-tables-only"));
        assert!(!plan.edits[0].after_content.contains("linker = \"gcc\""));
    }
}

#[test]
fn offload_migrate_preserves_quoted_watch_file_args_and_unrelated_export_assignments() {
    // 1. Quoted `watch_file` arguments containing spaces are pruned as whole AST argument spans,
    //    leaving valid bash syntax and preserving quoted surviving paths.
    let watch_dir = TempDir::new().expect("watch tempdir");
    init_git_repo(watch_dir.path());
    let watch_envrc = concat!(
        "strict_env\n",
        "watch_file \"../nix-opencode-lsp/a b.nix\" flake.nix\n",
        "watch_file '../nix-opencode-lsp/c d.nix' \"my dir/flake.lock\"\n",
        "watch_file \"../nix-opencode-lsp/only spaced.nix\"\n",
        "use flake git+https://github.com/caniko/harbor-rs.git#opencode-lsp\n",
        "use flake .\n",
    );
    fs::write(watch_dir.path().join(".envrc"), watch_envrc).expect("write watch .envrc");
    commit_all(watch_dir.path(), "initial");

    let plan = plan_offload_migration(watch_dir.path(), false).expect("plan watch_file");
    assert_eq!(plan.edits.len(), 1);
    assert!(
        plan.findings.is_empty(),
        "unexpected findings: {:?}",
        plan.findings
    );
    assert_eq!(
        plan.edits[0].after_content,
        "strict_env\nwatch_file flake.nix\nwatch_file \"my dir/flake.lock\"\nuse flake .\n"
    );
    apply_offload_migration(&plan).expect("apply watch_file migration");
    let bash_check = Command::new("bash")
        .arg("-n")
        .arg(watch_dir.path().join(".envrc"))
        .output()
        .expect("run bash -n");
    assert!(
        bash_check.status.success(),
        "rewritten .envrc failed bash -n: {}",
        String::from_utf8_lossy(&bash_check.stderr)
    );

    // Expanded watch_file arguments referencing nix-opencode-lsp are deferred to manual review.
    let complex_watch_dir = TempDir::new().expect("complex watch tempdir");
    init_git_repo(complex_watch_dir.path());
    let complex_watch_envrc = concat!(
        "watch_file \"../nix-opencode-lsp/${SUB}/a.nix\" flake.nix\n",
        "use flake git+https://github.com/caniko/harbor-rs.git#opencode-lsp\n",
        "use flake .\n",
    );
    fs::write(complex_watch_dir.path().join(".envrc"), complex_watch_envrc)
        .expect("write complex watch .envrc");
    commit_all(complex_watch_dir.path(), "initial");
    let complex_plan =
        plan_offload_migration(complex_watch_dir.path(), false).expect("plan complex watch");
    assert!(
        complex_plan.findings.iter().any(|f| {
            f.rule_id == "envrc.remove-opencode-lsp"
                && f.status == FindingStatus::ManualReviewRequired
        }),
        "expected manual-review finding for expanded watch_file arg: {:?}",
        complex_plan.findings
    );
    assert!(
        complex_plan.edits[0]
            .after_content
            .contains("watch_file \"../nix-opencode-lsp/${SUB}/a.nix\" flake.nix")
    );

    // 2. Multi-assignment `export` declarations retain unrelated assignments when retiring
    //    hardcoded `-rust-default-` overrides under `--allow-host-policy-retirement`.
    let export_dir = TempDir::new().expect("export tempdir");
    init_git_repo(export_dir.path());
    let export_envrc = concat!(
        "strict_env\n",
        "export RUSTC=/nix/store/hash-rust-default-1/bin/rustc APP_MODE=integration\n",
        "export PATH=\"/nix/store/hash-rust-default-1/bin:$PATH\" FOO=bar\n",
        "export PATH=\"/nix/store/hash-rust-default-1/bin:/opt/app/bin:$PATH\" BAZ=qux\n",
        "export -x RUSTDOC=/nix/store/hash-rust-default-1/bin/rustdoc KEEP_ME=1\n",
        "use flake .\n",
    );
    fs::write(export_dir.path().join(".envrc"), export_envrc).expect("write export .envrc");
    commit_all(export_dir.path(), "initial");

    let export_plan = plan_offload_migration(export_dir.path(), true).expect("plan export");
    assert_eq!(export_plan.edits.len(), 1);
    assert_eq!(
        export_plan.edits[0].after_content,
        concat!(
            "strict_env\n",
            "export APP_MODE=integration\n",
            "export FOO=bar\n",
            "export PATH=\"/opt/app/bin:$PATH\" BAZ=qux\n",
            "export -x RUSTDOC=/nix/store/hash-rust-default-1/bin/rustdoc KEEP_ME=1\n",
            "use flake .\n",
        )
    );
    assert!(
        export_plan.findings.iter().any(|f| {
            f.rule_id == "envrc.retire-hardcoded-rust-store"
                && f.status == FindingStatus::ManualReviewRequired
        }),
        "export with option flags must require manual review: {:?}",
        export_plan.findings
    );
    apply_offload_migration(&export_plan).expect("apply export migration");
    let export_bash = Command::new("bash")
        .arg("-n")
        .arg(export_dir.path().join(".envrc"))
        .output()
        .expect("run bash -n on export .envrc");
    assert!(
        export_bash.status.success(),
        "rewritten export .envrc failed bash -n: {}",
        String::from_utf8_lossy(&export_bash.stderr)
    );
}

#[test]
fn migration_only_retires_the_exact_harbor_lsp_target() {
    let dir = TempDir::new().unwrap();
    init_git_repo(dir.path());
    let keep = concat!(
        "watch_file ../nix-opencode-lsp/lib/default.nix\n",
        "use flake .#opencode-lsp-dev --override-input harbor-rs path:../harbor-rs\n",
        "use flake '.#opencode-lsp' --override-input nix-opencode-lsp path:../nix-opencode-lsp\n",
        "use flake github:caniko/harbor-rs#opencode-lsp-dev\n",
        "use flake github:other/harbor-rs#opencode-lsp\n",
        "use flake \"$PROJECT#opencode-lsp\" --override-input harbor-rs path:../harbor-rs\n",
    );
    fs::write(dir.path().join(".envrc"), format!(
        "{keep}use flake 'git+https://github.com/caniko/harbor.git?ref=trunk#rust-opencode-lsp'\n"
    )).unwrap();
    commit_all(dir.path(), "initial");
    let plan = plan_offload_migration(dir.path(), false).unwrap();
    apply_offload_migration(&plan).unwrap();
    assert_eq!(fs::read_to_string(dir.path().join(".envrc")).unwrap(), keep);
    assert!(
        !plan_offload_migration(dir.path(), false)
            .unwrap()
            .has_pending_edits()
    );
}

#[test]
fn combined_host_exports_are_retired_in_one_apply() {
    let dir = TempDir::new().unwrap();
    init_git_repo(dir.path());
    let envrc = concat!(
        "export RUSTC=/nix/store/hash-rust-default-1/bin/rustc NIX_CONFIG=\"min-free = 0\"\n",
        "export NIX_CONFIG='min-free = 0' KEEP='app mode' RUSTDOC=/nix/store/hash-rust-default-1/bin/rustdoc\n",
        "export PATH=\"/nix/store/hash-rust-default-1/bin:$PATH\" RUSTC_WRAPPER=''\n",
        "export RUSTC=/nix/store/hash-rust-default-1/bin/rustc NIX_CONFIG='min-free = 0; cores = 4'\n",
        "use flake .\n",
    );
    fs::write(dir.path().join(".envrc"), envrc).unwrap();
    commit_all(dir.path(), "initial");
    assert!(
        !plan_offload_migration(dir.path(), false)
            .unwrap()
            .has_pending_edits()
    );
    for flags in [&["--apply"][..], &["--check", "--diff"][..]] {
        let out = common::simit()
            .args([
                "offload",
                "migrate",
                "--allow-host-policy-retirement",
                "--repo",
            ])
            .arg(dir.path())
            .args(flags)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        if flags.contains(&"--check") {
            assert!(out.stdout.is_empty(), "{out:?}");
        }
        assert_eq!(
            fs::read_to_string(dir.path().join(".envrc")).unwrap(),
            "export KEEP='app mode'\nexport NIX_CONFIG='min-free = 0; cores = 4'\nuse flake .\n"
        );
    }
}
