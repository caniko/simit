use std::collections::BTreeMap;
use std::env;
use std::error::Error;
use std::fmt;
use std::io::{self, IsTerminal};
use std::process::Command;

use anyhow::{Context, Result, bail};
use camino::{Utf8Path, Utf8PathBuf};
use chrono::{DateTime, Utc};
use serde::Serialize;

use crate::cargo;
use crate::ci_audit::{self, AuditFinding, AuditProject, AuditReport};
use crate::cli::{
    ProjectsAction, ProjectsAuditArgs, ProjectsClearStateArgs, ProjectsCommand,
    ProjectsDiscoverArgs, ProjectsForgetArgs, ProjectsListArgs, ProjectsPruneArgs,
    ProjectsRegenerateArgs, ProjectsScanArgs, ProjectsShowArgs, ProjectsSort,
};
use crate::commands::init_ci;
use crate::config::ProjectConfig;
use crate::registry::{
    self, DiscoverOptions, DiscoverReport, FeatureStatus, ProjectEntry, Registry,
};

#[derive(Debug)]
pub struct CommandExit {
    code: i32,
    message: String,
}

impl CommandExit {
    pub(crate) fn new(code: i32, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    pub fn code(&self) -> i32 {
        self.code
    }
}

impl fmt::Display for CommandExit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl Error for CommandExit {}

pub fn run(command: ProjectsCommand) -> Result<()> {
    match command.action {
        ProjectsAction::List(args) => list(&args),
        ProjectsAction::Show(args) => show(args),
        ProjectsAction::Scan(args) => scan(&args),
        ProjectsAction::Audit(args) => audit(args),
        ProjectsAction::Facts(args) => super::projects_facts::run(args),
        ProjectsAction::Regenerate(args) => regenerate(&args),
        ProjectsAction::Update(args) => super::projects_update::run(args),
        ProjectsAction::UpdateGithubAdapter(args) => super::projects_update::adapter(args),
        ProjectsAction::UpdateForgejoAdapter(args) => super::projects_update::forgejo_adapter(args),
        ProjectsAction::Discover(args) => discover(args),
        ProjectsAction::Forget(args) => forget(&args),
        ProjectsAction::Prune(args) => prune(&args),
        ProjectsAction::ClearState(args) => clear_state(&args),
    }
}

fn regenerate(args: &ProjectsRegenerateArgs) -> Result<()> {
    if !args.ci && !args.release {
        bail!("select at least one of --ci or --release");
    }
    if args.write && args.diff {
        bail!("--diff is only available without --write");
    }
    if args.all && !args.paths.is_empty() {
        bail!("--all cannot be combined with explicit project paths");
    }

    let paths = if args.all {
        registry::load()?
            .projects
            .into_iter()
            .filter(|(path, entry)| {
                path.as_std_path().is_dir() && registry::uses_simit_features(&entry.features)
            })
            .map(|(path, _)| path)
            .collect::<Vec<_>>()
    } else if args.paths.is_empty() {
        vec![current_workspace_root()?]
    } else {
        args.paths
            .iter()
            .map(normalize_audit_path)
            .collect::<Result<Vec<_>>>()?
    };

    let executable = env::current_exe().context("locating simit executable")?;
    let mut failures = 0usize;
    for path in paths {
        println!("==> {path}");
        let target = registry::infer_project_ci_target(path.as_std_path()).unwrap_or(None);
        for feature in [args.ci.then_some("ci"), args.release.then_some("release")]
            .into_iter()
            .flatten()
        {
            let mut child = Command::new(&executable);
            child
                .current_dir(path.as_std_path())
                .args(["init", feature]);
            // The release destination resolves independently from
            // [release].github / [release].codeberg in `init release`, so only
            // the CI feature inherits the inferred workflow target. Passing the
            // CI platform to `init release` would override a GitHub release
            // target on a Crow/Forgejo CI project.
            if feature == "ci"
                && let Some(backend) = target
            {
                child.args(["--platform", backend.platform().as_str()]);
                if backend.provider() == crate::cli::CiProvider::Crow {
                    child.args(["--ci-provider", "crow"]);
                }
            }
            if !args.write {
                child.arg("--check");
                if args.diff {
                    child.arg("--diff");
                }
            }
            let output = child
                .output()
                .with_context(|| format!("running simit init {feature} in {path}"))?;
            print_child_output(&output.stdout);
            eprint_child_output(&output.stderr);
            if !output.status.success() {
                failures += 1;
                eprintln!("simit: {path}: init {feature} failed");
            }
        }
    }

    if failures == 0 {
        Ok(())
    } else {
        Err(CommandExit::new(
            if args.write { 2 } else { 1 },
            format!("regeneration failed for {failures} workflow operation(s)"),
        )
        .into())
    }
}

fn print_child_output(bytes: &[u8]) {
    if !bytes.is_empty() {
        print!("{}", String::from_utf8_lossy(bytes));
    }
}

fn eprint_child_output(bytes: &[u8]) {
    if !bytes.is_empty() {
        eprint!("{}", String::from_utf8_lossy(bytes));
    }
}

#[derive(Debug)]
struct FeatureFilter {
    name: String,
    status: Option<FeatureStatus>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttentionItem {
    Feature {
        feature: String,
        status: FeatureStatus,
    },
    Missing,
}

#[derive(Serialize)]
struct ProjectRecord<'a> {
    path: &'a Utf8Path,
    name: &'a str,
    first_seen: DateTime<Utc>,
    last_seen: DateTime<Utc>,
    features: &'a BTreeMap<String, FeatureStatus>,
}

fn list(args: &ProjectsListArgs) -> Result<()> {
    let registry = registry::load()?;
    let filters = args
        .features
        .iter()
        .map(|value| parse_feature_filter(value))
        .collect::<Result<Vec<_>>>()?;
    let mut projects = registry.projects.iter().collect::<Vec<_>>();
    projects.retain(|(_, entry)| filters.iter().all(|filter| matches_filter(entry, filter)));
    if !args.include_ephemeral {
        projects.retain(|(path, _)| !is_ephemeral_project_path(path));
    }
    sort_projects(&mut projects, args.sort);

    if args.json {
        let records = projects
            .iter()
            .map(|(path, entry)| record(path, entry))
            .collect::<Vec<_>>();
        println!("{}", serde_json::to_string_pretty(&records)?);
    } else {
        let show_issues = args.issues || !args.no_issues;
        let mut attention = Vec::new();
        for (path, entry) in projects {
            let items = attention_items_for_project(path, entry);
            println!("{}", format_list_line(path, entry, show_issues, &items));
            if show_issues && !items.is_empty() {
                attention.push((path, items));
            }
        }
        if show_issues {
            print_attention_footer(&attention);
        }
    }
    Ok(())
}

fn show(args: ProjectsShowArgs) -> Result<()> {
    let registry = registry::load()?;
    let path = match args.path {
        Some(path) => normalize_registry_path(&path)?,
        None => current_workspace_root()?,
    };

    let Some(entry) = registry.projects.get(&path) else {
        if args.json || path.as_std_path().exists() {
            bail!("project is not registered: {path}");
        }
        bail!("project path does not exist and is not registered: {path}");
    };

    if args.json {
        println!("{}", serde_json::to_string_pretty(&record(&path, entry))?);
    } else {
        let show_issues = args.issues || !args.no_issues;
        let attention = attention_items_for_project(&path, entry);
        if show_issues && !attention.is_empty() {
            println!(
                "{} project has {} issue{}: {}",
                attention_glyph(),
                attention.len(),
                if attention.len() == 1 { "" } else { "s" },
                format_attention_items(&attention)
            );
            println!();
        }
        print_project(&path, entry)?;
    }
    Ok(())
}

fn scan(args: &ProjectsScanArgs) -> Result<()> {
    let mut registry = registry::load()?;
    let mut touched = 0usize;
    let mut missing = Vec::new();
    let mut pruned = Vec::new();
    let now = Utc::now();

    for (path, entry) in &mut registry.projects {
        if entry_is_missing(path) {
            missing.push(path.clone());
            if args.prune {
                pruned.push(path.clone());
            }
            continue;
        }
        entry.features = registry::detect_feature_status(path.as_std_path());
        entry.last_seen = now;
        touched += 1;
    }

    for path in &pruned {
        registry.projects.remove(path);
    }

    if args.dry_run {
        println!(
            "would scan {touched} project{}",
            if touched == 1 { "" } else { "s" }
        );
        if !missing.is_empty() && !args.prune {
            println!(
                "would prune {} stale project{}",
                missing.len(),
                if missing.len() == 1 { "" } else { "s" }
            );
            for path in &missing {
                println!("  {path}");
            }
        } else if args.prune {
            println!(
                "would prune {} stale project{}",
                pruned.len(),
                if pruned.len() == 1 { "" } else { "s" }
            );
            for path in &pruned {
                println!("  {path}");
            }
        }
    } else {
        registry::save(&registry)?;
        println!(
            "scanned {touched} project{}",
            if touched == 1 { "" } else { "s" }
        );
        if !missing.is_empty() && !args.prune {
            println!(
                "{} project(s) missing on disk (use --prune to remove):",
                missing.len()
            );
            for path in &missing {
                println!("  {path}");
            }
        } else if args.prune {
            println!(
                "pruned {} stale project{}",
                pruned.len(),
                if pruned.len() == 1 { "" } else { "s" }
            );
        }
    }
    Ok(())
}

fn audit(args: ProjectsAuditArgs) -> Result<()> {
    let paths = if args.paths.is_empty() {
        vec![current_workspace_root()?]
    } else {
        args.paths
    };
    let mut projects = Vec::with_capacity(paths.len());
    let mut attention = 0usize;
    let mut tool_errors = 0usize;

    for path in paths {
        let path = normalize_audit_path(&path)?;
        let applicable = path.join("Cargo.toml").is_file()
            || path.join("pyproject.toml").is_file()
            || path.join("uv.lock").is_file()
            || path.join("flake.nix").is_file()
            || match ProjectConfig::load(path.as_std_path()) {
                Ok(config) => {
                    ci_audit::has_explicit_ci_config(&config) || config.ci.qualified_by.is_some()
                }
                Err(_) => true,
            };
        let forge = ci_audit::resolve_forge_identity(path.as_std_path());
        let mut project = AuditProject {
            path: path.clone(),
            name: None,
            applicable,
            provider: None,
            ci_status: FeatureStatus::Absent,
            platform: None,
            forge,
            changed_files: Vec::new(),
            missing_files: Vec::new(),
            extra_generated_files: Vec::new(),
            findings: Vec::new(),
            regenerate_command: None,
            errors: Vec::new(),
        };

        if applicable {
            project.name = registry::package_name_for_workspace(path.as_std_path()).ok();
            match registry::audit_ci(path.as_std_path()) {
                Ok(ci) => {
                    project.ci_status = ci.status;
                    project.provider = ci.provider.map(|provider| provider.as_str().to_owned());
                    project.platform = ci.platform;
                    project.forge = ci.forge;
                    project.changed_files = ci
                        .changed_files
                        .into_iter()
                        .map(|file| file.display().to_string())
                        .collect();
                    project.missing_files = ci
                        .missing_files
                        .into_iter()
                        .map(|file| file.display().to_string())
                        .collect();
                    project.extra_generated_files = ci
                        .extra_generated_files
                        .into_iter()
                        .map(|file| file.display().to_string())
                        .collect();
                    project.findings = ci.findings;
                    if !matches!(
                        project.ci_status,
                        FeatureStatus::HandRolled | FeatureStatus::Absent
                    ) {
                        match init_ci::project_regeneration_command(path.as_std_path()) {
                            Ok(command) => project.regenerate_command = command,
                            Err(err) => {
                                project.errors.push(format!("{err:#}"));
                                tool_errors += 1;
                            }
                        }
                    }
                }
                Err(err) => {
                    let structured = registry::audit_ci_with_findings(path.as_std_path());
                    project.ci_status = FeatureStatus::Drift;
                    project.forge = structured.forge;
                    project.findings = structured.findings;
                    project.errors.push(format!("{err:#}"));
                    tool_errors += 1;
                }
            }
        } else if let Ok(workflows) = registry::collect_workflow_files(path.as_std_path()) {
            project.findings = ci_audit::validate_workflows(&workflows);
        }

        let has_actionable_finding = project.findings.iter().any(|finding| {
            matches!(
                finding,
                AuditFinding::InvalidWorkflow { .. } | AuditFinding::ForgeMismatch { .. }
            )
        });
        if (project.applicable && project.ci_status != FeatureStatus::Managed)
            || has_actionable_finding
        {
            attention += 1;
        }
        projects.push(project);
    }

    if args.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&AuditReport {
                schema_version: 1,
                generator_version: env!("CARGO_PKG_VERSION").to_owned(),
                projects,
            })?
        );
    } else {
        for project in &projects {
            let status = status_label(project.ci_status);
            let target = match (&project.provider, &project.platform) {
                (Some(provider), Some(platform)) => format!(" [{provider}/{platform}]"),
                (Some(provider), None) => format!(" [{provider}]"),
                _ => String::new(),
            };
            let detail = if project.errors.is_empty() {
                String::new()
            } else {
                format!(" ({})", project.errors.join("; "))
            };
            println!("{status:<12} {}{target}{detail}", project.path);
            if !project.changed_files.is_empty() {
                println!("  changed: {}", project.changed_files.join(", "));
            }
            if !project.missing_files.is_empty() {
                println!("  missing: {}", project.missing_files.join(", "));
            }
            if !project.extra_generated_files.is_empty() {
                println!(
                    "  extra-generated: {}",
                    project.extra_generated_files.join(", ")
                );
            }
            for finding in &project.findings {
                if matches!(
                    finding,
                    AuditFinding::InvalidWorkflow { .. }
                        | AuditFinding::UnsupportedConfig { .. }
                        | AuditFinding::ForgeMismatch { .. }
                ) {
                    println!("  {}: {}", finding.kind(), finding.display_summary());
                }
            }
            if let Some(command) = &project.regenerate_command {
                println!("  regenerate: {command}");
            }
        }
    }
    if tool_errors > 0 {
        Err(CommandExit::new(
            2,
            format!("live CI audit failed for {tool_errors} project(s)"),
        )
        .into())
    } else if attention > 0 {
        Err(CommandExit::new(
            1,
            format!("live CI audit found attention items in {attention} project(s)"),
        )
        .into())
    } else {
        Ok(())
    }
}

fn normalize_audit_path(path: &Utf8PathBuf) -> Result<Utf8PathBuf> {
    if !path.as_std_path().is_dir() {
        bail!("audit path is not a directory: {path}");
    }
    registry::canonical_project_path(path.as_std_path())
}

fn discover(args: ProjectsDiscoverArgs) -> Result<()> {
    let root = if let Some(root) = args.root {
        root
    } else {
        let current = env::current_dir().context("reading current directory")?;
        Utf8PathBuf::from_path_buf(current).map_err(|path| {
            anyhow::anyhow!("current directory is not valid UTF-8: {}", path.display())
        })?
    };
    let root = match registry::canonical_project_path(root.as_std_path()) {
        Ok(root) if root.as_std_path().is_dir() => root,
        Ok(root) => {
            return Err(
                CommandExit::new(2, format!("discovery root is not a directory: {root}")).into(),
            );
        }
        Err(err) => {
            return Err(CommandExit::new(
                2,
                format!("could not start discovery from {root}: {err:#}"),
            )
            .into());
        }
    };

    let opts = DiscoverOptions {
        max_depth: args
            .max_depth
            .unwrap_or_else(|| DiscoverOptions::default().max_depth),
        follow_symlinks: args.follow_symlinks,
        include_empty: args.include_empty,
        extra_skip_dirs: args.skip,
    };

    let report = if args.dry_run {
        registry::discover_under_dry_run(root.as_std_path(), &opts)?
    } else {
        registry::discover_under(root.as_std_path(), &opts)?
    };

    if args.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print_discover_report(&root, &report)?;
    }
    Ok(())
}

fn forget(args: &ProjectsForgetArgs) -> Result<()> {
    let path = normalize_registry_path(&args.path)?;
    let mut registry = registry::load()?;
    if registry.projects.remove(&path).is_none() {
        bail!("project is not registered: {path}");
    }
    registry::save(&registry)?;
    println!("forgot {path}");
    Ok(())
}

fn print_discover_report(root: &Utf8Path, report: &DiscoverReport) -> Result<()> {
    print_discover_section("Registered:", &report.registered)?;
    print_discover_section("Refreshed:", &report.refreshed)?;
    if !report.skipped_empty.is_empty() {
        println!(
            "Skipped (no simit features): {} project{}",
            report.skipped_empty.len(),
            if report.skipped_empty.len() == 1 {
                ""
            } else {
                "s"
            }
        );
    }
    if !report.errors.is_empty() {
        println!("Errors:");
        for (path, message) in &report.errors {
            println!("  {}  {path}", path.file_name().unwrap_or("<root>"));
            println!("    {message}");
        }
    }
    println!(
        "discovered {} projects under {} ({} new, {} refreshed, {} skipped, {} errors)",
        report.registered.len() + report.refreshed.len(),
        root,
        report.registered.len(),
        report.refreshed.len(),
        report.skipped_empty.len(),
        report.errors.len()
    );
    Ok(())
}

fn print_discover_section(label: &str, paths: &[Utf8PathBuf]) -> Result<()> {
    if paths.is_empty() {
        return Ok(());
    }
    println!("{label}");
    for path in paths {
        let features = registry::detect_feature_status(path.as_std_path());
        let marker = if registry::uses_simit_features(&features) {
            ""
        } else {
            "  [no simit features]"
        };
        println!("  {}  {path}{marker}", discover_display_name(path)?);
    }
    Ok(())
}

fn discover_display_name(path: &Utf8Path) -> Result<String> {
    registry::package_name_for_workspace(path.as_std_path())
        .with_context(|| format!("resolving package name for {path}"))
}

fn prune(args: &ProjectsPruneArgs) -> Result<()> {
    let mut registry = registry::load()?;
    let stale = registry
        .projects
        .keys()
        .filter(|path| !path.as_std_path().exists())
        .cloned()
        .collect::<Vec<_>>();

    if args.dry_run {
        println!(
            "would prune {} stale project{}",
            stale.len(),
            if stale.len() == 1 { "" } else { "s" }
        );
        for path in &stale {
            println!("  {path}");
        }
    } else {
        for path in &stale {
            registry.projects.remove(path);
        }
        registry::save(&registry)?;
        println!(
            "pruned {} stale project{}",
            stale.len(),
            if stale.len() == 1 { "" } else { "s" }
        );
    }
    Ok(())
}

fn clear_state(args: &ProjectsClearStateArgs) -> Result<()> {
    let path = registry::registry_path()?;
    if args.dry_run {
        println!("would clear project registry state at {path}");
    } else {
        registry::save(&Registry::default())?;
        println!("cleared project registry state at {path}");
    }
    Ok(())
}

fn parse_feature_filter(value: &str) -> Result<FeatureFilter> {
    let (name, status) = match value.split_once('=') {
        Some((name, status)) => (name, Some(parse_feature_status(status)?)),
        None => (value, None),
    };
    if !registry::KNOWN_FEATURES.contains(&name) {
        bail!(
            "unknown feature `{name}`; valid features: {}",
            registry::KNOWN_FEATURES.join(", ")
        );
    }
    Ok(FeatureFilter {
        name: name.to_owned(),
        status,
    })
}

fn parse_feature_status(value: &str) -> Result<FeatureStatus> {
    match value {
        "managed" => Ok(FeatureStatus::Managed),
        "managed+extra" => Ok(FeatureStatus::ManagedExtra),
        "drift" => Ok(FeatureStatus::Drift),
        "hand-rolled" => Ok(FeatureStatus::HandRolled),
        "configured" => Ok(FeatureStatus::Configured),
        "conflicted" => Ok(FeatureStatus::Conflicted),
        "installed" => Ok(FeatureStatus::Installed),
        "absent" => Ok(FeatureStatus::Absent),
        _ => bail!(
            "unknown feature status `{value}`; valid statuses: managed, managed+extra, drift, hand-rolled, configured, conflicted, installed, absent"
        ),
    }
}

fn matches_filter(entry: &ProjectEntry, filter: &FeatureFilter) -> bool {
    let status = entry
        .features
        .get(&filter.name)
        .copied()
        .unwrap_or(FeatureStatus::Absent);
    match filter.status {
        Some(expected) => status == expected,
        None => status != FeatureStatus::Absent,
    }
}

fn sort_projects(projects: &mut Vec<(&Utf8PathBuf, &ProjectEntry)>, sort: ProjectsSort) {
    projects.sort_by(|(left_path, left), (right_path, right)| {
        let primary = match sort {
            ProjectsSort::Name => left.name.cmp(&right.name),
            ProjectsSort::Path => left_path.cmp(right_path),
            ProjectsSort::LastSeen => left.last_seen.cmp(&right.last_seen).reverse(),
            ProjectsSort::FirstSeen => left.first_seen.cmp(&right.first_seen).reverse(),
        };
        primary.then_with(|| left_path.cmp(right_path))
    });
}

fn format_list_line(
    path: &Utf8Path,
    entry: &ProjectEntry,
    show_issues: bool,
    attention: &[AttentionItem],
) -> String {
    let indicator = if registry::uses_simit_features(&entry.features) {
        "*"
    } else {
        "-"
    };
    let attention_marker = if show_issues && !attention.is_empty() {
        format!("{} ", attention_glyph())
    } else {
        String::new()
    };
    let features = registry::KNOWN_FEATURES
        .iter()
        .filter(|feature| {
            entry
                .features
                .get(**feature)
                .is_some_and(|status| *status != FeatureStatus::Absent)
        })
        .map(|feature| format_feature_token(feature, entry.features.get(*feature).copied()))
        .collect::<Vec<_>>()
        .join(" ");
    format!(
        "{attention_marker}{indicator} {} {}  [{features}]",
        entry.name, path
    )
}

fn format_feature_token(feature: &str, status: Option<FeatureStatus>) -> String {
    match status.unwrap_or(FeatureStatus::Absent) {
        FeatureStatus::Managed | FeatureStatus::Configured | FeatureStatus::Installed => {
            feature.to_owned()
        }
        FeatureStatus::ManagedExtra
        | FeatureStatus::Drift
        | FeatureStatus::HandRolled
        | FeatureStatus::Conflicted => {
            format!("{feature}({})", status_label(status.unwrap()))
        }
        FeatureStatus::Absent => feature.to_owned(),
    }
}

fn print_project(path: &Utf8Path, entry: &ProjectEntry) -> Result<()> {
    println!("name: {}", entry.name);
    println!("path: {path}");
    println!("first_seen: {}", entry.first_seen.to_rfc3339());
    println!("last_seen: {}", entry.last_seen.to_rfc3339());
    if !entry_is_missing(path)
        && let Some(command) = init_ci::project_regeneration_command(path.as_std_path())?
    {
        println!("regen: {command}");
    }
    println!();
    if entry_is_missing(path) {
        println!("feature     status (features as of last successful scan)");
    } else {
        println!("feature     status");
    }
    println!("-------     ------");
    for feature in registry::KNOWN_FEATURES {
        let status = entry
            .features
            .get(*feature)
            .copied()
            .unwrap_or(FeatureStatus::Absent);
        println!("{feature:<11} {}", status_label(status));
    }
    Ok(())
}

fn status_label(status: FeatureStatus) -> &'static str {
    match status {
        FeatureStatus::Managed => "managed",
        FeatureStatus::ManagedExtra => "managed+extra",
        FeatureStatus::Drift => "drift",
        FeatureStatus::HandRolled => "hand-rolled",
        FeatureStatus::Configured => "configured",
        FeatureStatus::Conflicted => "conflicted",
        FeatureStatus::Installed => "installed",
        FeatureStatus::Absent => "absent",
    }
}

pub fn attention_items(features: &BTreeMap<String, FeatureStatus>) -> Vec<AttentionItem> {
    let mut items = Vec::new();
    for feature in ["hooks", "ci", "flake", "changelog"] {
        let Some(status) = features.get(feature).copied() else {
            continue;
        };
        let needs_attention = matches!(
            (feature, status),
            ("hooks", FeatureStatus::Conflicted)
                | ("ci" | "flake" | "changelog", FeatureStatus::Drift)
        );
        if needs_attention {
            items.push(AttentionItem::Feature {
                feature: feature.to_owned(),
                status,
            });
        }
    }
    items
}

fn attention_items_for_project(path: &Utf8Path, entry: &ProjectEntry) -> Vec<AttentionItem> {
    if is_ephemeral_project_path(path) {
        Vec::new()
    } else {
        let mut items = Vec::new();
        if entry_is_missing(path) {
            items.push(AttentionItem::Missing);
        }
        items.extend(attention_items(&entry.features));
        items
    }
}

pub fn entry_is_missing(path: &Utf8Path) -> bool {
    !path.as_std_path().exists()
}

fn is_ephemeral_project_path(path: &Utf8Path) -> bool {
    let path = path.as_str();
    path == "/tmp" || path.starts_with("/tmp/")
}

fn print_attention_footer(attention: &[(&Utf8PathBuf, Vec<AttentionItem>)]) {
    if attention.is_empty() {
        return;
    }
    println!();
    println!("{} project(s) need attention:", attention.len());
    for (path, items) in attention {
        println!("  {path}   {}", format_attention_items(items));
    }
}

fn format_attention_items(items: &[AttentionItem]) -> String {
    items
        .iter()
        .map(|item| match item {
            AttentionItem::Feature { feature, status } => {
                format!("{feature}={}", status_label(*status))
            }
            AttentionItem::Missing => "missing".to_owned(),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn attention_glyph() -> String {
    if io::stdout().is_terminal() && env::var_os("NO_COLOR").is_none() {
        "\x1b[33m!\x1b[0m".to_owned()
    } else {
        "!".to_owned()
    }
}

fn record<'a>(path: &'a Utf8Path, entry: &'a ProjectEntry) -> ProjectRecord<'a> {
    ProjectRecord {
        path,
        name: &entry.name,
        first_seen: entry.first_seen,
        last_seen: entry.last_seen,
        features: &entry.features,
    }
}

fn current_workspace_root() -> Result<Utf8PathBuf> {
    match cargo::metadata_for_current_dir() {
        Ok(metadata) => registry::canonical_project_path(metadata.workspace_root.as_std_path()),
        Err(err) if format!("{err:#}").contains("could not find Cargo.toml") => {
            bail!("no Rust workspace detected; pass a project PATH")
        }
        Err(err) => Err(err).context("detecting current workspace root"),
    }
}

fn normalize_registry_path(path: &Utf8Path) -> Result<Utf8PathBuf> {
    if path.as_std_path().exists() {
        return registry::canonical_project_path(path.as_std_path());
    }
    if path.is_absolute() {
        return Ok(path.to_owned());
    }
    let current = env::current_dir().context("reading current directory")?;
    let joined = current.join(path);
    Utf8PathBuf::from_path_buf(joined)
        .map_err(|path| anyhow::anyhow!("project path is not valid UTF-8: {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn features(items: &[(&str, FeatureStatus)]) -> BTreeMap<String, FeatureStatus> {
        items
            .iter()
            .map(|(feature, status)| ((*feature).to_owned(), *status))
            .collect()
    }

    #[test]
    fn attention_classifier_flags_hooks_conflicted() {
        let items = attention_items(&features(&[("hooks", FeatureStatus::Conflicted)]));

        assert_eq!(items.len(), 1);
        assert_eq!(
            items[0],
            AttentionItem::Feature {
                feature: "hooks".to_owned(),
                status: FeatureStatus::Conflicted,
            }
        );
    }

    #[test]
    fn attention_classifier_flags_flake_drift() {
        let items = attention_items(&features(&[("flake", FeatureStatus::Drift)]));

        assert_eq!(items.len(), 1);
        assert_eq!(
            items[0],
            AttentionItem::Feature {
                feature: "flake".to_owned(),
                status: FeatureStatus::Drift,
            }
        );
    }

    #[test]
    fn attention_classifier_ignores_non_issue_hook_states() {
        assert_eq!(
            attention_items(&features(&[("hooks", FeatureStatus::Configured)])).len(),
            0
        );
        assert_eq!(
            attention_items(&features(&[("hooks", FeatureStatus::Installed)])).len(),
            0
        );
    }

    #[test]
    fn attention_classifier_ignores_managed_and_installed_features() {
        let items = attention_items(&features(&[
            ("flake", FeatureStatus::Managed),
            ("ci", FeatureStatus::Managed),
            ("changelog", FeatureStatus::Managed),
            ("hooks", FeatureStatus::Installed),
        ]));

        assert_eq!(items.len(), 0);
    }
}
