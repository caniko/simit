use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use crate::cargo;
use crate::cli::{FlakeScopeArg, FlakeTargetArg, InitFlakeCommand};
use crate::commands::upgrade;
use crate::config::{FlakeBackend, FlakeMode, FlakeScope, ProjectConfig};
use crate::project::{self, GeneratedFile, Languages};
use crate::python;
use crate::registry::{self, FeatureStatus};
use crate::render::diff::unified_diff;
use crate::render::flake;

const HOOK_REMOVAL_NOTES: &[(&str, &str)] = &[
    // When a generated hook is removed, add its CI-side replacement here so
    // `simit init flake --check --diff` can explain the migration inline.
    (
        "cargo-audit",
        "the equivalent CI check now lives in .forgejo/workflows/ci.yaml::Audit dependencies",
    ),
];

pub fn run(command: InitFlakeCommand) -> Result<()> {
    let current_dir = std::env::current_dir().context("reading current directory")?;
    if cargo::find_manifest(&current_dir).is_err() {
        if python::find_project_root(&current_dir).is_ok() {
            return run_python(command);
        }
        return run_generic(command);
    }

    validate_init_flags(&command)?;

    let cross_targets = resolve_cross_targets(&command);

    let metadata = cargo::metadata_for_current_dir()?;
    let workspace_root = metadata.workspace_root.as_std_path();
    if unmanaged_plan(&command, workspace_root)? {
        return Ok(());
    }
    let cfg = ProjectConfig::load(workspace_root)?;
    // Cross mode generates an authoritative, project-owned multi-target flake.nix,
    // which is fundamentally incompatible with custom flake mode (where simit only
    // manages hook files and never touches flake.nix). Surface the conflict instead
    // of silently dropping --cross.
    if cross_targets.is_some() && cfg.flake.mode == FlakeMode::Custom {
        bail!(
            "--cross cannot be combined with flake.mode = \"custom\"; cross mode generates an authoritative multi-target flake.nix. Set flake.mode = \"canonical\" (or remove it) in simit.toml to use --cross"
        );
    }
    let mut languages = project::detect_languages(workspace_root)?;
    languages.nix = true;
    let rust_edition = cargo::rustfmt_edition(&metadata)?;
    let rust_version = workspace_rust_version(&metadata);
    let audit_tools = resolve_audit_tools(workspace_root, &cfg, languages, &metadata)?;
    let mut all_files = flake::files_with_components(
        &languages,
        &rust_edition,
        rust_version.as_deref(),
        cross_targets.as_deref(),
        audit_tools,
        &cfg.flake.components,
    );
    crate::monorepo::compose_formatter_modules(&cfg, workspace_root, &mut all_files)?;
    // The MSRV manifest belongs to the generated shell, not to hook policy.
    // A custom flake owns its toolchain selection and any existing manifest.
    if cfg.flake.mode == FlakeMode::Custom {
        all_files.retain(|file| file.relative_path != Path::new("rust-toolchain-msrv.toml"));
    }
    // Cross mode generates a project-owned multi-target flake.nix, so it always
    // operates at full scope regardless of any configured default.
    let scope = if cross_targets.is_some() {
        FlakeScope::Full
    } else {
        resolve_scope(command.scope, &cfg, workspace_root)
    };
    let files = scoped_files(&all_files, scope);

    if command.print {
        print_tail(&files, scope);
        return Ok(());
    }

    validate_hooks_only_policy(workspace_root, &files, scope, languages, &rust_edition)?;

    if command.check {
        check_files(
            workspace_root,
            &files,
            languages,
            &rust_edition,
            rust_version.as_deref(),
            &cfg,
            scope,
            command.diff,
            cross_targets.is_some(),
            audit_tools,
        )?;
        return upgrade::update_readme_badges_if_present(workspace_root, true, command.diff);
    }

    if scope == FlakeScope::HooksOnly {
        return hooks_only_tail(workspace_root, &files, command.plan_json);
    }

    let flake_path = workspace_root.join("flake.nix");
    if cfg.flake.mode == FlakeMode::Custom {
        return custom_mode_tail(workspace_root, &files, command.plan_json);
    }

    // In cross mode the generated flake.nix is canonical and authoritative, so
    // never try to patch an existing single-target flake into it; overwrite it
    // with the generated multi-target flake instead (handled by the final
    // write below).
    if cross_targets.is_none() && flake_path.exists() {
        let content = fs::read_to_string(&flake_path)
            .with_context(|| format!("reading {}", flake_path.display()))?;
        // Derive the contract from the generated module itself so the
        // patched flake can never disagree with the file written next to it.
        let generated_module_needs_package = files
            .iter()
            .find(|file| file.relative_path == Path::new("nix/treefmt.nix"))
            .is_some_and(|file| flake::treefmt_module_wants_rustfmt_package(&file.content));
        let content = if scope == FlakeScope::Full && rust_version.is_some() {
            flake::migrate_msrv_toolchain(&content)?
        } else {
            content
        };
        let patched = flake::patch_existing(&content, audit_tools, generated_module_needs_package)?;
        let mut patched_files = files;
        let flake_file = patched_files
            .iter_mut()
            .find(|file| file.relative_path == Path::new("flake.nix"))
            .expect("flake.nix is generated");
        flake_file.content = patched;
        return write_tail(workspace_root, &patched_files, command.plan_json);
    }

    write_tail(workspace_root, &files, command.plan_json)
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "Keep the public command entry point's owned argument API"
)]
pub fn run_python(command: InitFlakeCommand) -> Result<()> {
    validate_init_flags(&command)?;
    if command.cross {
        bail!("--cross is only supported for Rust projects");
    }

    let project = python::project_for_current_dir()?;
    let workspace_root = project.workspace_root.as_std_path();
    if unmanaged_plan(&command, workspace_root)? {
        return Ok(());
    }
    let cfg = ProjectConfig::load(workspace_root)?;
    let mut languages = project::detect_languages(workspace_root)?;
    languages.nix = true;
    languages.uv_python = true;
    let mut all_files = flake::python_files(&languages, &project, &cfg.flake.components);
    crate::monorepo::compose_formatter_modules(&cfg, workspace_root, &mut all_files)?;
    let scope = resolve_python_scope(command.scope, &cfg, workspace_root);
    let files = scoped_files(&all_files, scope);

    if command.print {
        print_tail(&files, scope);
        return Ok(());
    }

    validate_hooks_only_policy(workspace_root, &files, scope, languages, "2024")?;

    if command.check {
        check_files(
            workspace_root,
            &files,
            languages,
            "2024",
            None,
            &cfg,
            scope,
            command.diff,
            false,
            flake::AuditTools::default(),
        )?;
        return upgrade::update_readme_badges_if_present(workspace_root, true, command.diff);
    }

    if scope == FlakeScope::HooksOnly {
        return hooks_only_tail(workspace_root, &files, command.plan_json);
    }

    let flake_path = workspace_root.join("flake.nix");
    if cfg.flake.mode == FlakeMode::Custom {
        return custom_mode_tail(workspace_root, &files, command.plan_json);
    }

    if flake_path.exists() {
        bail!(
            "refusing to replace existing Python flake.nix; set [flake].mode = \"custom\" and [flake].backend = \"harbor-py\" in simit.toml, or move the existing flake before rerunning"
        );
    }

    write_tail(workspace_root, &files, command.plan_json)
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "Keep the public command entry point's owned argument API"
)]
pub fn run_generic(command: InitFlakeCommand) -> Result<()> {
    validate_init_flags(&command)?;
    if command.cross {
        bail!("--cross is only supported for Rust projects");
    }

    let current_dir = std::env::current_dir().context("reading current directory")?;
    if unmanaged_plan(
        &command,
        &find_generic_root(&current_dir).unwrap_or_else(|_| current_dir.clone()),
    )? {
        return Ok(());
    }
    let workspace_root = find_generic_root(&current_dir)?;
    let cfg = ProjectConfig::load(&workspace_root)?;
    if cfg.flake.backend == FlakeBackend::PyHarbor {
        bail!(
            "[flake].backend = \"py-harbor\" requires a uv Python project (pyproject.toml and uv.lock)"
        );
    }
    if cfg.flake.backend != FlakeBackend::Generic {
        bail!(
            "could not find a Cargo.toml or uv Python project in {}; set [flake].backend = \"generic\" and [flake].mode = \"custom\" in simit.toml",
            workspace_root.display()
        );
    }
    if cfg.flake.mode != FlakeMode::Custom {
        bail!("generic backend requires flake.mode = \"custom\"");
    }

    let mut languages = project::detect_languages(&workspace_root)?;
    languages.nix = true;
    let mut all_files = flake::generic_files(&languages, &cfg.flake.components);
    crate::monorepo::compose_formatter_modules(&cfg, &workspace_root, &mut all_files)?;
    let scope = resolve_python_scope(command.scope, &cfg, &workspace_root);
    let files = scoped_files(&all_files, scope);

    if command.print {
        flake::print_files(&hook_files(&files));
        return Ok(());
    }

    validate_hooks_only_policy(&workspace_root, &files, scope, languages, "2024")?;

    if command.check {
        check_files(
            &workspace_root,
            &files,
            languages,
            "2024",
            None,
            &cfg,
            scope,
            command.diff,
            false,
            flake::AuditTools::default(),
        )?;
        return upgrade::update_readme_badges_if_present(&workspace_root, true, command.diff);
    }

    if !workspace_root.join("flake.nix").exists() {
        bail!(
            "custom flake mode requires an existing flake.nix; simit will manage hook files but will not generate a canonical flake"
        );
    }
    if scope == FlakeScope::HooksOnly && !command.plan_json {
        println!(
            "note: hooks-only scope leaves existing flake.nix untouched; review it before taking project ownership"
        );
    }
    write_tail(&workspace_root, &hook_files(&files), command.plan_json)
}

/// Update plans only maintain flake/hook files simit already manages, so an
/// unmanaged project yields an empty plan before any adoption-time check.
fn unmanaged_plan(command: &InitFlakeCommand, workspace_root: &Path) -> Result<bool> {
    if !command.plan_json || registry::detect_flake_status(workspace_root) != FeatureStatus::Absent
    {
        return Ok(false);
    }
    project::CiUpdatePlan::new(vec![], vec![], vec![]).print()?;
    Ok(true)
}

fn find_generic_root(start: &Path) -> Result<PathBuf> {
    for dir in start.ancestors() {
        if dir.join("simit.toml").exists() || dir.join("flake.nix").exists() {
            return Ok(dir.to_path_buf());
        }
    }
    bail!(
        "could not find a Cargo.toml or uv Python project in {} or its parents; set [flake].backend = \"generic\" and [flake].mode = \"custom\" in simit.toml",
        start.display()
    )
}

/// Resolve the cross targets for the flake. Returns `None` when `--cross` is
/// absent (single-target mode), otherwise the requested targets, defaulting to
/// all five targets when `--cross` is set without any `--target`.
fn resolve_cross_targets(command: &InitFlakeCommand) -> Option<Vec<FlakeTargetArg>> {
    if !command.cross {
        return None;
    }
    if command.targets.is_empty() {
        return Some(FlakeTargetArg::all().to_vec());
    }
    Some(command.targets.clone())
}

fn resolve_audit_tools(
    workspace_root: &Path,
    cfg: &ProjectConfig,
    languages: Languages,
    metadata: &cargo::Metadata,
) -> Result<flake::AuditTools> {
    if !languages.rust {
        return Ok(flake::AuditTools::default());
    }

    Ok(flake::AuditTools {
        audit: true,
        deny: cfg.ci.with_deny
            || workspace_root.join("deny.toml").exists()
            || existing_ci_contains(workspace_root, "cargo deny check")?
            || existing_ci_contains(workspace_root, "cargo-deny deny check")?,
        pyo3: cargo::has_pyo3_dep(&metadata.packages),
    })
}

fn existing_ci_contains(workspace_root: &Path, needle: &str) -> Result<bool> {
    for dir in [".forgejo/workflows", ".github/workflows"] {
        let path = workspace_root.join(dir);
        let entries = match fs::read_dir(&path) {
            Ok(entries) => entries,
            Err(error) if error.kind() == ErrorKind::NotFound => continue,
            Err(error) => return Err(error).with_context(|| format!("reading {}", path.display())),
        };

        for entry in entries {
            let entry = entry.with_context(|| format!("reading entry in {}", path.display()))?;
            if !entry
                .file_type()
                .with_context(|| format!("reading file type for {}", entry.path().display()))?
                .is_file()
            {
                continue;
            }
            let content = fs::read_to_string(entry.path())
                .with_context(|| format!("reading {}", entry.path().display()))?;
            if content.contains(needle) {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn flake_requires_docs_shell(workspace_root: &Path, flake_content: &str) -> Result<bool> {
    let advertises_docs_or_site_outputs = [
        "docs =",
        "site =",
        "website =",
        "docsPackage =",
        "mdbook",
        "plinth-project.toml",
    ]
    .iter()
    .any(|snippet| flake_content.contains(snippet));

    if advertises_docs_or_site_outputs {
        return Ok(true);
    }

    Ok(
        existing_ci_contains(workspace_root, "cargo doc --no-deps --all-features")?
            || existing_ci_contains(workspace_root, "nix build .#docs")?
            || existing_ci_contains(workspace_root, "nix build .#site")?
            || existing_ci_contains(workspace_root, "nix build .#website")?,
    )
}

fn workspace_rust_version(metadata: &cargo::Metadata) -> Option<String> {
    metadata
        .packages
        .iter()
        .filter(|package| metadata.workspace_members.contains(&package.id))
        .filter_map(|package| package.rust_version.as_deref())
        .filter_map(|version| {
            let normalized = normalize_rust_version(version);
            semver::Version::parse(&normalized)
                .ok()
                .map(|parsed| (parsed, version.to_owned()))
        })
        .max_by(|left, right| left.0.cmp(&right.0))
        .map(|(_, version)| version)
}

fn normalize_rust_version(version: &str) -> String {
    match version.matches('.').count() {
        0 => format!("{version}.0.0"),
        1 => format!("{version}.0"),
        _ => version.to_owned(),
    }
}

fn resolve_scope(
    cli_scope: Option<FlakeScopeArg>,
    cfg: &ProjectConfig,
    workspace_root: &Path,
) -> FlakeScope {
    if let Some(scope) = cli_scope {
        return match scope {
            FlakeScopeArg::HooksOnly => FlakeScope::HooksOnly,
            FlakeScopeArg::Full => FlakeScope::Full,
        };
    }

    if let Some(scope) = cfg.flake.scope {
        return scope;
    }

    if has_existing_full_scope_adoption(workspace_root, cfg) {
        FlakeScope::Full
    } else {
        FlakeScope::HooksOnly
    }
}

fn resolve_python_scope(
    cli_scope: Option<FlakeScopeArg>,
    cfg: &ProjectConfig,
    workspace_root: &Path,
) -> FlakeScope {
    if let Some(scope) = cli_scope {
        return match scope {
            FlakeScopeArg::HooksOnly => FlakeScope::HooksOnly,
            FlakeScopeArg::Full => FlakeScope::Full,
        };
    }

    if let Some(scope) = cfg.flake.scope {
        return scope;
    }

    if workspace_root.join("flake.nix").exists() {
        FlakeScope::HooksOnly
    } else {
        FlakeScope::Full
    }
}

fn has_existing_full_scope_adoption(workspace_root: &Path, cfg: &ProjectConfig) -> bool {
    if cfg.flake.mode == FlakeMode::Custom {
        return false;
    }

    let Ok(content) = fs::read_to_string(workspace_root.join("flake.nix")) else {
        return false;
    };

    workspace_root.join("nix/treefmt.nix").exists()
        && (content.contains("crane.url = \"github:ipetkov/crane\"")
            || content.contains("crane.follows = \"rs-harbor/crane\"")
            || content.contains("crane.follows = \"harbor-rs/crane\"")
            || content.contains("crane.follows = \"harbor/crane\""))
        && (content.contains("rustToolchain = pkgs.rust-bin.stable.latest.default.override")
            || content.contains("rs-harbor.lib.mkToolchain")
            || content.contains("harbor-rs.lib.mkToolchain")
            || content.contains("harbor.lib.rust.mkToolchain"))
        && (content.contains("package = craneLib.buildPackage")
            || content.contains("package = buildCache.withRustCache"))
}

fn scoped_files(files: &[GeneratedFile], scope: FlakeScope) -> Vec<GeneratedFile> {
    match scope {
        FlakeScope::HooksOnly => files
            .iter()
            .filter(|file| file.relative_path == Path::new("nix/pre-commit.nix"))
            .cloned()
            .collect(),
        FlakeScope::Full => files.to_vec(),
    }
}

fn checked_file_label(scope: FlakeScope) -> &'static str {
    match scope {
        FlakeScope::HooksOnly => "hook files",
        FlakeScope::Full => "flake and hook files",
    }
}

fn scope_arg_hint(scope: FlakeScope) -> &'static str {
    match scope {
        FlakeScope::HooksOnly => "",
        FlakeScope::Full => " --scope full",
    }
}

#[allow(
    clippy::too_many_arguments,
    reason = "Keep the generated-file inputs and verification switches explicit"
)]
fn check_files(
    workspace_root: &Path,
    files: &[GeneratedFile],
    languages: Languages,
    rust_edition: &str,
    rust_version: Option<&str>,
    cfg: &ProjectConfig,
    scope: FlakeScope,
    show_diff: bool,
    cross: bool,
    audit_tools: flake::AuditTools,
) -> Result<()> {
    let mut mismatches = Vec::new();
    let mut notes = Vec::new();
    let mut diffs = Vec::new();

    for file in files {
        if cfg.flake.mode == FlakeMode::Custom && file.relative_path == Path::new("flake.nix") {
            let path = workspace_root.join(&file.relative_path);
            match fs::read_to_string(&path) {
                Ok(actual) => {
                    let dev_flake = fs::read_to_string(workspace_root.join("dev/flake.nix")).ok();
                    let missing = flake::custom_wiring_mismatches_with_dev_flake(
                        &actual,
                        dev_flake.as_deref(),
                        &cfg.flake,
                        flake_requires_docs_shell(workspace_root, &actual)?,
                    );
                    mismatches.extend(missing);
                    // The custom flake is never rewritten, so a call-site /
                    // module signature disagreement would otherwise surface
                    // only at Nix evaluation time. Fail the check instead.
                    let manages_treefmt_module = files
                        .iter()
                        .any(|file| file.relative_path == Path::new("nix/treefmt.nix"));
                    if manages_treefmt_module {
                        let module_path = workspace_root.join("nix/treefmt.nix");
                        if let Ok(module_actual) = fs::read_to_string(&module_path)
                            && let Some(mismatch) =
                                flake::treefmt_call_module_mismatch(&actual, &module_actual)
                        {
                            mismatches.push(format!(
                                "nix/treefmt.nix disagrees with custom flake.nix: {mismatch}"
                            ));
                        }
                    }
                    if mismatches.is_empty() {
                        continue;
                    }
                }
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    mismatches.push("flake.nix is missing; custom flake mode requires a project-owned flake.nix".to_owned());
                }
                Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
            }
            continue;
        }

        let path = workspace_root.join(&file.relative_path);
        match fs::read_to_string(&path) {
            Ok(actual) if file.relative_path == Path::new("flake.nix") => {
                if cfg.flake.mode != FlakeMode::Custom
                    && scope == FlakeScope::Full
                    && rust_version.is_some()
                {
                    let migrated = flake::migrate_msrv_toolchain(&actual)?;
                    if migrated != actual {
                        mismatches.push(
                            "flake.nix needs the source-backed MSRV manifest migration".to_owned(),
                        );
                        if show_diff {
                            diffs.push(unified_diff("flake.nix", &actual, &migrated));
                        }
                        continue;
                    }
                }
                // In cross mode the multi-target flake is canonical, so it must
                // match exactly; the hook-wiring escape hatch (which a stale
                // single-target flake would satisfy) is only valid for the
                // single-target path.
                if actual == file.content
                    || (!cross
                        && flake::has_required_wiring_in_root(workspace_root, &actual, audit_tools))
                {
                    continue;
                }
                let message = if cross {
                    "flake.nix does not match the generated cross flake"
                } else {
                    "flake.nix is missing generated hook wiring"
                };
                mismatches.push(message.to_owned());
                if show_diff {
                    diffs.push(unified_diff("flake.nix", &actual, &file.content));
                }
            }
            Ok(actual) if file.relative_path == Path::new("nix/treefmt.nix") => {
                if actual == file.content
                    || (cfg
                        .monorepo
                        .as_ref()
                        .is_none_or(|m| m.formatter_modules.is_empty())
                        && flake::is_generated_treefmt(&actual, &languages, rust_edition))
                {
                    continue;
                }
                mismatches.push("nix/treefmt.nix does not match the generated policy contract; custom or imported policies require evaluated evidence".to_owned());
                if show_diff {
                    diffs.push(unified_diff("nix/treefmt.nix", &actual, &file.content));
                }
            }
            Ok(actual) if file.relative_path == Path::new("nix/pre-commit.nix") => {
                if actual == file.content
                    || flake::has_required_pre_commit_with_components(
                        &actual,
                        &languages,
                        rust_version,
                        audit_tools,
                        &cfg.flake.components,
                    )
                {
                    continue;
                }
                mismatches.push("nix/pre-commit.nix is missing generated hook wiring".to_owned());
                if show_diff {
                    notes.extend(pre_commit_removal_notes(&actual, &file.content));
                    diffs.push(unified_diff("nix/pre-commit.nix", &actual, &file.content));
                }
            }
            Ok(actual) if actual == file.content => {}
            Ok(actual) => {
                mismatches.push(format!("{} differs", file.relative_path.display()));
                if show_diff {
                    diffs.push(unified_diff(
                        &file.relative_path.display().to_string(),
                        &actual,
                        &file.content,
                    ));
                }
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {
                mismatches.push(format!("{} is missing", file.relative_path.display()));
            }
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        }
    }

    // Managed mode rewrites both files together, so verify the on-disk pair
    // agrees the same way the write path guarantees. (Custom mode checks
    // this inline above since its flake is never rewritten.)
    if cfg.flake.mode != FlakeMode::Custom {
        let flake_disk = workspace_root.join("flake.nix");
        let module_disk = workspace_root.join("nix/treefmt.nix");
        if let (Ok(flake_actual), Ok(module_actual)) = (
            fs::read_to_string(&flake_disk),
            fs::read_to_string(&module_disk),
        ) && let Some(mismatch) =
            flake::treefmt_call_module_mismatch(&flake_actual, &module_actual)
        {
            mismatches.push(format!(
                "nix/treefmt.nix disagrees with flake.nix call site: {mismatch}"
            ));
        }
    }

    if mismatches.is_empty() {
        Ok(())
    } else if diffs.is_empty() {
        bail!(
            "{} are not up to date; run `simit init flake{}`:\n{}",
            checked_file_label(scope),
            scope_arg_hint(scope),
            mismatches.join("\n")
        );
    } else {
        let note_block = if notes.is_empty() {
            String::new()
        } else {
            format!("{}\n", notes.join("\n"))
        };
        bail!(
            "{} are not up to date; run `simit init flake{}`:\n{}\n{}{}",
            checked_file_label(scope),
            scope_arg_hint(scope),
            mismatches.join("\n"),
            note_block,
            diffs.join("\n")
        );
    }
}

fn hook_files(files: &[GeneratedFile]) -> Vec<GeneratedFile> {
    files
        .iter()
        .filter(|file| {
            file.relative_path != Path::new("flake.nix")
                && file.relative_path != Path::new("rust-toolchain-msrv.toml")
        })
        .cloned()
        .collect()
}

fn validate_init_flags(command: &InitFlakeCommand) -> Result<()> {
    if command.check && command.print {
        bail!("init flake accepts only one of --check or --print");
    }
    if command.diff && !command.check {
        bail!("init flake --diff requires --check");
    }
    Ok(())
}

fn print_tail(files: &[GeneratedFile], scope: FlakeScope) {
    flake::print_files(files);
    if scope == FlakeScope::Full {
        flake::print_existing_flake_note();
    }
}

fn write_tail(workspace_root: &Path, files: &[GeneratedFile], plan_json: bool) -> Result<()> {
    if plan_json {
        // The updater cannot fetch: changed input declarations need a new lock.
        if let Some(flake) = files
            .iter()
            .find(|file| file.relative_path == Path::new("flake.nix"))
            && fs::read_to_string(workspace_root.join("flake.nix")).ok()
                != Some(flake.content.clone())
        {
            let declared = flake_inputs(&flake.content);
            let current = flake_inputs(
                &fs::read_to_string(workspace_root.join("flake.nix")).unwrap_or_default(),
            );
            let locked = locked_root_inputs(workspace_root)?;
            if declared != current || !declared.keys().eq(locked.iter()) {
                bail!(
                    "generated flake.nix changes input declarations (now {:?}) that flake.lock locks as {locked:?}; run `simit init flake` and update flake.lock outside the updater",
                    declared.keys().collect::<Vec<_>>()
                );
            }
        }
        return project::CiUpdatePlan::new(files.to_vec(), vec![], vec![]).print();
    }
    project::write_generated_files(workspace_root, files)?;
    upgrade::update_readme_badges_if_present(workspace_root, false, false)?;
    registry::touch_current_project_or_warn([
        ("flake", FeatureStatus::Managed),
        ("hooks", FeatureStatus::Installed),
    ]);
    Ok(())
}

// Hooks-only is also useful for scaffolding a new project. Once a flake
// exists, however, removing standalone formatters requires policy coverage.
fn validate_hooks_only_policy(
    root: &Path,
    files: &[GeneratedFile],
    scope: FlakeScope,
    languages: Languages,
    edition: &str,
) -> Result<()> {
    if scope != FlakeScope::HooksOnly || !root.join("flake.nix").exists() {
        return Ok(());
    }
    let uses_treefmt = files.iter().any(|file| {
        file.relative_path == Path::new("nix/pre-commit.nix")
            && file.content.contains("treefmtWrapper")
    });
    if uses_treefmt {
        let policy = fs::read_to_string(root.join("nix/treefmt.nix")).unwrap_or_default();
        if !flake::is_generated_treefmt(&policy, &languages, edition) {
            bail!(
                "hooks-only update requires a recognized generated treefmt policy before removing standalone formatter hooks; custom or imported policies need evaluated coverage evidence. Review `simit init flake --scope full --print` for the generated policy contract"
            );
        }
        let flake_content = fs::read_to_string(root.join("flake.nix"))?;
        if let Some(mismatch) = flake::treefmt_call_module_mismatch(&flake_content, &policy) {
            bail!("hooks-only update requires matching treefmt wiring: {mismatch}");
        }
    }
    Ok(())
}

fn hooks_only_tail(workspace_root: &Path, files: &[GeneratedFile], plan_json: bool) -> Result<()> {
    if workspace_root.join("flake.nix").exists() && !plan_json {
        println!(
            "note: hooks-only scope leaves existing flake.nix untouched; review it before taking project ownership"
        );
    }
    write_tail(workspace_root, files, plan_json)
}

fn custom_mode_tail(workspace_root: &Path, files: &[GeneratedFile], plan_json: bool) -> Result<()> {
    let flake_path = workspace_root.join("flake.nix");
    if !flake_path.exists() {
        bail!(
            "custom flake mode requires an existing flake.nix; simit will manage hook files but will not generate a canonical flake"
        );
    }
    // Atomic migration: the generated nix/treefmt.nix and the custom
    // flake.nix call-site must agree on rustfmtPackage before anything
    // is written, otherwise evaluation breaks on the next flake command.
    let hook_files = hook_files(files);
    if let Some(generated_module) = hook_files
        .iter()
        .find(|file| file.relative_path == Path::new("nix/treefmt.nix"))
    {
        let flake_content = fs::read_to_string(&flake_path)
            .with_context(|| format!("reading {}", flake_path.display()))?;
        if let Some(mismatch) =
            flake::treefmt_call_module_mismatch(&flake_content, &generated_module.content)
        {
            bail!(
                "refusing to write nix/treefmt.nix: {mismatch} (custom flake.nix is never rewritten)"
            );
        }
    }
    write_tail(workspace_root, &hook_files, plan_json)
}

fn pre_commit_removal_notes(actual: &str, generated: &str) -> Vec<String> {
    let existing_hooks = extract_pre_commit_hook_names(actual);
    let generated_hooks = extract_pre_commit_hook_names(generated);

    if existing_hooks.is_empty() {
        return Vec::new();
    }

    existing_hooks
        .difference(&generated_hooks)
        .map(|hook| match hook_removal_note(hook) {
            Some(target) => format!("note: pre-commit hook '{hook}' will be removed; {target}"),
            None => format!("note: pre-commit hook '{hook}' will be removed"),
        })
        .collect()
}

fn hook_removal_note(hook: &str) -> Option<&'static str> {
    HOOK_REMOVAL_NOTES
        .iter()
        .find_map(|(name, note)| (*name == hook).then_some(*note))
}

fn extract_pre_commit_hook_names(content: &str) -> BTreeSet<String> {
    let mut hooks = BTreeSet::new();
    let mut depth = 0i32;

    for line in content.lines() {
        let trimmed = line.trim();
        if depth == 1
            && !trimmed.is_empty()
            && !trimmed.starts_with('#')
            && !trimmed.starts_with('{')
            && trimmed != "}"
        {
            let Some((name, remainder)) = trimmed.split_once('=') else {
                update_nix_brace_depth(&mut depth, line);
                continue;
            };
            let name = name.trim();
            if !name.is_empty()
                && name
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.'))
                && remainder.trim_start().starts_with('{')
            {
                hooks.insert(name.to_owned());
            }
        }

        update_nix_brace_depth(&mut depth, line);
    }

    hooks
}

fn update_nix_brace_depth(depth: &mut i32, line: &str) {
    for ch in line.chars() {
        match ch {
            '{' => *depth += 1,
            '}' => *depth -= 1,
            _ => {}
        }
    }
}

/// Input declarations of a flake by name: `inputs.NAME…` bindings at the top
/// level or `NAME…` bindings directly inside a top-level `inputs = { … }`
/// block, each with the text of its nested lines.
// ponytail: a line scanner for one binding per line, as simit renders flakes;
// anything it misses fails the lock comparison closed rather than open.
fn flake_inputs(content: &str) -> BTreeMap<String, String> {
    let identifier = |name: &str| {
        !name.is_empty()
            && name
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '\''))
    };
    let first = |text: &str| {
        text.split(|ch: char| ch == '.' || ch == '=' || ch.is_whitespace())
            .next()
            .unwrap_or_default()
            .to_owned()
    };
    let mut inputs = BTreeMap::<String, String>::new();
    let mut depth = 0i32;
    let mut block = None;
    let mut current: Option<(String, i32)> = None;
    for line in content.lines() {
        let trimmed = line.trim();
        if let Some((name, base)) = &current
            && depth > *base
        {
            if !trimmed.starts_with('#') {
                inputs.entry(name.clone()).or_default().push_str(trimmed);
            }
        } else {
            current = None;
            let key = first(trimmed);
            if depth == 1 && key == "inputs" {
                match trimmed.strip_prefix("inputs.") {
                    Some(rest) => current = Some((first(rest), depth)),
                    None => block = Some(2),
                }
            } else if block == Some(depth) && identifier(&key) {
                current = Some((key, depth));
            }
            if let Some((name, _)) = &current {
                inputs.entry(name.clone()).or_default().push_str(trimmed);
            }
        }
        update_nix_brace_depth(&mut depth, line);
        if block.is_some_and(|inner| depth < inner) {
            block = None;
        }
    }
    inputs.retain(|name, _| identifier(name));
    inputs
}

fn locked_root_inputs(workspace_root: &Path) -> Result<BTreeSet<String>> {
    let path = workspace_root.join("flake.lock");
    let lock: serde_json::Value = match fs::read_to_string(&path) {
        Ok(text) => {
            serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))?
        }
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(BTreeSet::new()),
        Err(error) => return Err(error).with_context(|| format!("reading {}", path.display())),
    };
    let root = lock["root"].as_str().unwrap_or("root");
    Ok(lock["nodes"][root]["inputs"]
        .as_object()
        .map(|inputs| inputs.keys().cloned().collect())
        .unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::{extract_pre_commit_hook_names, flake_inputs, pre_commit_removal_notes};

    #[test]
    fn removal_notes_use_specific_mapping_when_available() {
        let actual = r"{
  cargo-audit = {
    enable = true;
  };
  cargo-fmt = {
    enable = true;
  };
}
";
        let generated = r"{
  cargo-fmt = {
    enable = true;
  };
}
";

        let notes = pre_commit_removal_notes(actual, generated);
        assert_eq!(
            notes,
            vec![
                "note: pre-commit hook 'cargo-audit' will be removed; the equivalent CI check now lives in .forgejo/workflows/ci.yaml::Audit dependencies"
            ]
        );
    }

    #[test]
    fn removal_notes_fall_back_for_unknown_hooks() {
        let actual = r"{
  custom-check = {
    enable = true;
  };
}
";

        let notes = pre_commit_removal_notes(actual, "{}\n");
        assert_eq!(
            notes,
            vec!["note: pre-commit hook 'custom-check' will be removed"]
        );
    }

    #[test]
    fn extractor_ignores_nested_attributes() {
        let hooks = extract_pre_commit_hook_names(
            r"{
  cargo-msrv = {
    stages = {
      pre-push = true;
    };
  };
}
",
        );

        assert!(hooks.contains("cargo-msrv"));
        assert!(!hooks.contains("stages"));
        assert!(!hooks.contains("pre-push"));
    }

    #[test]
    fn inputs_cover_block_and_dotted_declarations_with_their_sources() {
        let flake = r#"{
  description = "inputs.ignored = text";
  inputs = {
    # commented.url = "x";
    nixpkgs.follows = "harbor/nixpkgs";
    treefmt-nix = {
      url = "github:numtide/treefmt-nix";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };
  inputs.crane.url = "github:ipetkov/crane";
  outputs = { self, ... }: { inputs = {}; };
}
"#;
        let inputs = flake_inputs(flake);
        assert_eq!(
            inputs.keys().collect::<Vec<_>>(),
            ["crane", "nixpkgs", "treefmt-nix"]
        );
        // A same-named input with another source is a different declaration.
        let moved = flake_inputs(&flake.replace(
            "github:numtide/treefmt-nix",
            "github:numtide/treefmt-nix/other",
        ));
        assert_eq!(
            moved.keys().collect::<Vec<_>>(),
            inputs.keys().collect::<Vec<_>>()
        );
        assert_ne!(moved["treefmt-nix"], inputs["treefmt-nix"]);
        assert_eq!(moved["crane"], inputs["crane"]);
    }
}
