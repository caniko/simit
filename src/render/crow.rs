//! Crow CI workflow rendering.
//!
//! This module deliberately owns only project-side workflow templates. It
//! does not invoke Crow or talk to a Crow server.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use serde::Serialize;
use serde_json::{Value, json};

use crate::cargo::Package;
use crate::cli::{CrowWorkflowFormat, Runtime};
use crate::config::{AtticConfig, CrowCiConfig, CrowVariable, PrebuildConfig};
use crate::project::GeneratedFile;
use crate::render::ci::{
    CiOptions, OmCiMode, STEP_CARGO_CLIPPY, STEP_CARGO_DOC, STEP_CARGO_FMT, STEP_CARGO_PACKAGE,
    STEP_CARGO_TEST, STEP_SELF_CHECK, SelfCheckOptions,
};
use crate::render::release_workflow::ReleaseWorkflowInputs;
use crate::user_config::{ResolvedCiRunners, ResolvedRunner};

use super::{cargo_tools::Tool, ci};

const DEFAULT_CROW_NIX_IMAGE: &str = "ghcr.io/cachix/devenv:latest";
pub(super) const SCCACHE_PROBE: &str = "command -v sccache >/dev/null 2>&1 || { echo 'sccache is enabled but missing from the Crow image' >&2; exit 1; }";
pub(super) const SCCACHE_STATS: &str = "sccache --show-stats || true";

pub struct FilesRequest<'a> {
    pub format: CrowWorkflowFormat,
    pub crow: &'a CrowCiConfig,
    pub runtime: Runtime,
    pub package: &'a Package,
    pub file_suffix: Option<&'a str>,
    pub self_check: SelfCheckOptions<'a>,
    pub runners: &'a ResolvedCiRunners,
    pub options: CiOptions,
    pub step_runners: &'a BTreeMap<String, ResolvedRunner>,
}

#[derive(Debug, Serialize)]
struct Workflow {
    name: String,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    labels: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    platform: Option<String>,
    when: Vec<BTreeMap<String, Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    skip_clone: Option<bool>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    variables: BTreeMap<String, CrowVariable>,
    #[serde(skip_serializing_if = "Option::is_none")]
    workspace: Option<Workspace>,
    steps: Vec<Step>,
}

#[derive(Serialize)]
struct WorkflowWithClone {
    #[serde(flatten)]
    workflow: Workflow,
    #[serde(skip_serializing_if = "Option::is_none")]
    clone: Option<Value>,
}

fn clone_step(depth: u32) -> Value {
    json!([{
        "name": "clone",
        "image": CROW_CLONE_PLUGIN,
        "settings": { "depth": depth, "lfs": false },
    }])
}

#[derive(Debug, Serialize)]
struct Workspace {
    base: String,
    path: String,
}

#[derive(Debug, Serialize)]
struct Step {
    name: String,
    image: String,
    commands: Vec<String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    environment: BTreeMap<String, Value>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    depends_on: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    directory: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    entrypoint: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    failure: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    temp_volumes: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    when: Vec<BTreeMap<String, Value>>,
}

impl Step {
    fn new(name: impl Into<String>, image: &str) -> Self {
        Self {
            name: name.into(),
            image: image.to_owned(),
            commands: Vec::new(),
            environment: BTreeMap::new(),
            depends_on: Vec::new(),
            directory: None,
            entrypoint: None,
            failure: None,
            temp_volumes: Vec::new(),
            when: Vec::new(),
        }
    }

    fn command(mut self, command: impl Into<String>) -> Self {
        self.commands.push(command.into());
        self
    }

    fn commands(mut self, commands: impl IntoIterator<Item = String>) -> Self {
        self.commands.extend(commands);
        self
    }

    fn secret(mut self, name: &str) -> Self {
        self.environment
            .insert(name.to_owned(), json!({ "from_secret": name }));
        self
    }
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "Keep the public renderer's owned request API"
)]
pub fn files(request: FilesRequest<'_>) -> Result<Vec<GeneratedFile>> {
    files_for_scope(&request, false)
}

pub(crate) fn primary_files(request: &FilesRequest<'_>) -> Result<Vec<GeneratedFile>> {
    files_for_scope(request, true)
}

fn files_for_scope(request: &FilesRequest<'_>, primary_only: bool) -> Result<Vec<GeneratedFile>> {
    request.crow.validate_runtime(request.runtime)?;
    request
        .crow
        .validate_step_runners(!request.step_runners.is_empty())?;
    if request.options.independent_lanes {
        bail!("independent_lanes requires GitHub Actions Rust/Nix CI");
    }
    if request.options.with_nix_cargo_cache {
        bail!("with_nix_cargo_cache requires the Actions provider");
    }
    if request.options.with_msrv && request.package.rust_version.is_none() {
        bail!("--with-msrv requires package.rust-version in Cargo.toml");
    }

    let image = image_for(request);
    let suffix = request.file_suffix;
    let mut files = if !request.options.repository_checks
        && (request.options.check_command.is_some()
            || request.crow.check_command.is_some()
            || (request.options.om_ci == OmCiMode::Replace
                && !request.options.with_docs
                && !request.options.with_msrv))
    {
        Vec::new()
    } else {
        vec![GeneratedFile {
            relative_path: crow_path("build", suffix, request.format),
            content: render_workflow(
                WorkflowWithClone {
                    workflow: named(
                        build_workflow(
                            request.crow,
                            request.runtime,
                            request.package,
                            &image,
                            request.self_check,
                            request.runners,
                            &request.options,
                            request.step_runners,
                        ),
                        "build",
                        suffix,
                    ),
                    clone: request.crow.shallow_clone.then(|| clone_step(1)),
                },
                request.format,
            )?,
        }]
    };

    if !primary_only && request.options.publish_crates && request.package.is_publishable() {
        files.push(GeneratedFile {
            relative_path: crow_path("publish-crate", suffix, request.format),
            content: render_workflow(
                named(
                    publish_workflow(
                        request.crow,
                        request.runtime,
                        request.package,
                        &image,
                        &request.options,
                    ),
                    "publish-crate",
                    suffix,
                ),
                request.format,
            )?,
        });
    }

    if !primary_only && request.options.with_artifacts {
        files.push(GeneratedFile {
            relative_path: crow_path("release-artifacts", suffix, request.format),
            content: render_workflow(
                named(
                    artifacts_workflow(
                        request.crow,
                        request.runtime,
                        request.package,
                        &image,
                        request.runners,
                        &request.options,
                    ),
                    "release-artifacts",
                    suffix,
                ),
                request.format,
            )?,
        });
    }

    Ok(files)
}

#[allow(
    clippy::too_many_arguments,
    reason = "The workflow consumes separate resolved configuration, runner, and package inputs"
)]
fn build_workflow(
    config: &CrowCiConfig,
    runtime: Runtime,
    package: &Package,
    image: &str,
    self_check: SelfCheckOptions<'_>,
    runners: &ResolvedCiRunners,
    options: &CiOptions,
    step_runners: &BTreeMap<String, ResolvedRunner>,
) -> Workflow {
    let mut steps = Vec::new();
    let prefix = command_prefix(runtime);
    let locked = if runtime == Runtime::Cargo {
        " --locked"
    } else {
        ""
    };
    let tool_command = |tool: Tool, command: &str| {
        if config.combine_steps {
            tool.crow_scoped(command)
        } else {
            tool.crow(command)
        }
    };
    let mut setup = Step::new("project-setup", image);
    setup = setup.commands(options.extra_setup.clone());
    if !options.extra_setup.is_empty() {
        steps.push(setup);
    }

    if runtime == Runtime::Nix {
        steps.push(
            Step::new("nix-config", image)
                .command("nix --version")
                .command("export NIX_CONFIG=\"experimental-features = nix-command flakes\""),
        );
    }

    if runtime == Runtime::Nix
        && options.repository_checks
        && options
            .components
            .contains(&crate::config::CiComponent::FlakeWiring)
    {
        steps.push(step("flake-wiring", image, super::flake_wiring_check()));
    }

    if let Some(command) = &config.check_command {
        if let Some(secret) = &config.check_push_secret {
            let mut push = step("project-check-push", image, command.clone()).secret(secret);
            push.when.push(condition("event", "push"));
            steps.push(push);
            let mut pr = step("project-check-pr", image, command.clone());
            pr.when.push(condition("event", "pull_request"));
            steps.push(pr);
        } else if let Some(secret) = &config.check_secret {
            steps.push(step("project-check", image, command.clone()).secret(secret));
        } else {
            steps.push(step("project-check", image, command.clone()));
        }
    } else if let Some(command) = options.check_command.as_deref() {
        if runtime == Runtime::Nix
            && let Some(command) = options.flake_check_command()
        {
            steps.push(step("nix-check", image, command.to_owned()));
        }
        let command = if runtime == Runtime::Cargo {
            with_rust_component("clippy", &with_rust_component("rustfmt", command))
        } else {
            ci::project_check_command(runtime, command)
        };
        steps.push(step(ci::STEP_PROJECT_CHECK, image, command));
    } else {
        if options.repository_checks {
            steps.push(step(
                if runtime == Runtime::Nix {
                    ci::STEP_FORMAT
                } else {
                    STEP_CARGO_FMT
                },
                image,
                if runtime == Runtime::Nix {
                    // Crow preprocesses dollars before invoking the shell. Escape
                    // this generated shell/Nix command, including \${...}, so its
                    // runtime expressions survive that separate expansion layer.
                    ci::NIX_FORMAT_COMMAND.replace('$', "$$")
                } else {
                    with_rust_component(
                        "rustfmt",
                        &ci::cargo_format_command(package, options).replace('$', "$$"),
                    )
                },
            ));
        }
        if options.repository_checks && options.with_audit {
            let clone = "git -c http.lowSpeedLimit=1024 -c http.lowSpeedTime=30 clone --depth 1 https://github.com/RustSec/advisory-db.git";
            let command = if runtime == Runtime::Nix {
                let tools = "nix shell --extra-experimental-features 'nix-command flakes' nixpkgs#git nixpkgs#cargo-audit nixpkgs#cargo -c ";
                format!(
                    "if [ -f Cargo.lock ]; then {prefix}cargo metadata --format-version=1 --locked >/dev/null; else {prefix}cargo metadata --format-version=1 >/dev/null; fi && tmp=$$(mktemp -d) && trap 'rm -rf \"$$tmp\"' EXIT && {tools}{clone} \"$$tmp/advisory-db\" && {tools}cargo-audit audit --db \"$$tmp/advisory-db\" --no-fetch"
                )
            } else {
                tool_command(
                    Tool::Audit,
                    &format!(
                        "if [ -f Cargo.lock ]; then cargo metadata --format-version=1 --locked >/dev/null; else cargo metadata --format-version=1 >/dev/null; fi\n{clone} \"$bin/advisory-db\"\ncargo-audit audit --db \"$bin/advisory-db\" --no-fetch"
                    ),
                )
            };
            steps.push(step("cargo-audit", image, command));
        }
        if options.repository_checks && options.with_deny {
            let command = match runtime {
                Runtime::Cargo => {
                    tool_command(Tool::Deny, "cargo-deny deny check bans licenses sources")
                }
                Runtime::Nix => format!("{prefix}cargo deny check bans licenses sources"),
            };
            steps.push(step("cargo-deny", image, command));
        }
        if runtime == Runtime::Nix
            && options.om_ci != OmCiMode::Replace
            && let Some(command) = options.flake_check_command()
        {
            steps.push(step("nix-check", image, command.to_owned()));
        }
        if options.om_ci != OmCiMode::Replace {
            if options.with_nextest && runtime == Runtime::Nix {
                steps.push(step(
                    "nextest-tool",
                    image,
                    format!("{prefix}cargo-nextest --version"),
                ));
            }
            let selector = ci::package_selector(package, options);
            let mut combined_nextest = Vec::new();
            let no_default = ci::needs_no_default_pass(package, options);
            for pass in [false, true].into_iter().filter(|pass| !pass || no_default) {
                let harness = match (options.with_nextest, runtime) {
                    (true, Runtime::Cargo) => "cargo-nextest nextest run",
                    (true, Runtime::Nix) => "cargo nextest run",
                    (false, _) => "cargo test",
                };
                let name = if options.with_nextest {
                    "cargo-nextest"
                } else {
                    STEP_CARGO_TEST
                };
                let name = if pass {
                    format!("{name}-no-default-features")
                } else {
                    name.to_owned()
                };
                for (selection, targets, members) in ci::test_selections(package, options, pass) {
                    let features = ci::feature_args(options, members, pass);
                    let no_fail_fast = if options.single_pass {
                        " --no-fail-fast"
                    } else {
                        ""
                    };
                    let test = format!(
                        "{prefix}{harness}{locked}{no_fail_fast}{features}{selection}{targets}"
                    );
                    let name = if members.is_some() {
                        format!("{name}-{}", targets.trim_start_matches(" --"))
                    } else {
                        name.clone()
                    };
                    if options.with_nextest && runtime == Runtime::Cargo {
                        if config.combine_steps {
                            combined_nextest.push(test);
                        } else {
                            steps.push(step(name, image, Tool::Nextest.crow(&test)));
                        }
                    } else {
                        steps.push(step(name, image, test.replace('$', "$$")));
                    }
                }
                if options.with_nextest
                    && !options.unit_tests_only
                    && ci::has_doctests(package, options)
                {
                    let features = ci::feature_args(options, None, pass);
                    steps.push(step(
                        format!("{name}-doctests"),
                        image,
                        format!("{prefix}cargo test{locked} --doc{features}{selector}")
                            .replace('$', "$$"),
                    ));
                }
                let name = if pass {
                    format!("{STEP_CARGO_CLIPPY}-no-default-features")
                } else {
                    STEP_CARGO_CLIPPY.to_owned()
                };
                let targets = ci::clippy_targets(package, options);
                let features = ci::feature_args(options, None, pass);
                let command = format!(
                    "{prefix}cargo clippy{locked}{targets}{features}{selector} -- --deny warnings"
                )
                .replace('$', "$$");
                let command = if runtime == Runtime::Cargo && (!config.combine_steps || !pass) {
                    with_rust_component("clippy", &command)
                } else {
                    command
                };
                steps.push(step(name, image, command));
            }
            if !combined_nextest.is_empty() {
                let nextest_body = if options.single_pass && combined_nextest.len() > 1 {
                    let mut script = String::from("nextest_failed=0\n");
                    for cmd in &combined_nextest {
                        writeln!(
                            script,
                            "set +e\n(\nset -e\n{cmd}\n)\nif [ \"$?\" -ne 0 ]; then nextest_failed=1; fi\nset -e"
                        )
                        .expect("write");
                    }
                    script.push_str("exit \"$nextest_failed\"");
                    script
                } else {
                    combined_nextest.join("\n")
                };
                steps.push(step(
                    "cargo-nextest",
                    image,
                    Tool::Nextest.crow_scoped(&nextest_body),
                ));
            }
        }
        if options.with_docs {
            steps.push(step(
                STEP_CARGO_DOC,
                image,
                format!(
                    "{prefix}cargo doc{locked}{} --no-deps --all-features",
                    ci::package_selector(package, options)
                ),
            ));
        }
        if options.with_msrv {
            steps.push(step(
                "cargo-msrv",
                image,
                ci::msrv_check_command(runtime, package, options, runtime == Runtime::Cargo)
                    .replace('$', "$$"),
            ));
        }
        if options.repository_checks && options.om_ci != OmCiMode::Off {
            steps.push(
                Step::new("om-ci", image)
                    .command(format!("nix run \"{}\" -- ci run", options.omnix_ref)),
            );
        }
        if options.om_ci != OmCiMode::Replace
            && package.is_publishable()
            && options.workspace_strategy != crate::cli::WorkspaceStrategy::Aggregate
        {
            steps.push(step(
                STEP_CARGO_PACKAGE,
                image,
                format!(
                    "{prefix}cargo package{locked} --allow-dirty --list{}",
                    ci::package_selector(package, options)
                ),
            ));
        }
    }
    if self_check.enabled {
        let mut command = String::from("cargo run -- init ci --ci-provider crow");
        if self_check.workspace {
            command.push_str(" --workspace");
        }
        if options.workspace_strategy == crate::cli::WorkspaceStrategy::Aggregate {
            command.push_str(" --workspace-strategy aggregate");
        }
        for package in self_check.packages {
            command.push_str(" --package ");
            command.push_str(package);
        }
        command.push_str(" --check");
        steps.push(step(STEP_SELF_CHECK, image, command));
        if self_check.release {
            steps.push(step(
                "release-self-check",
                image,
                "cargo run -- init release --ci-provider crow --check --diff".to_owned(),
            ));
        }
    }

    if config.combine_steps {
        steps.sort_by_key(|step| match step.name.as_str() {
            "project-setup" => 0,
            STEP_CARGO_FMT => 1,
            "cargo-audit" | "cargo-deny" => 2,
            name if name.starts_with(STEP_CARGO_CLIPPY) => 3,
            name if (name.starts_with(STEP_CARGO_TEST) || name.starts_with("cargo-nextest"))
                && !name.ends_with("-doctests") =>
            {
                4
            }
            name if name.ends_with("-doctests") => 5,
            _ => 6,
        });
        if options.single_pass {
            let mut combined = Step::new("cargo-ci", image);
            let mut checks = Vec::new();
            for step in steps {
                if step.name == "project-setup" {
                    combined = combined.commands(step.commands);
                } else {
                    checks.push(step);
                }
            }
            if !checks.is_empty() {
                let mut script = String::from("simit_failed=0\nsimit_summary=\"\"\n");
                for check in checks {
                    let body = check.commands.join("\n");
                    writeln!(
                        script,
                        "printf '\\n=== [single-pass] %s ===\\n' '{name}'\n\
set +e\n\
(\n\
set -e\n\
{body}\n\
)\n\
simit_rc=$$?\n\
set -e\n\
if [ \"$$simit_rc\" -eq 0 ]; then\n\
  simit_summary=\"$${{simit_summary}}PASS  {name}\\n\"\n\
else\n\
  simit_failed=1\n\
  simit_summary=\"$${{simit_summary}}FAIL  {name} (exit $$simit_rc)\\n\"\n\
fi",
                        name = check.name,
                    )
                    .expect("write");
                }
                script.push_str(
                    "printf '\\n=== Single-Pass CI Accounting ===\\n%b' \"$$simit_summary\"\n\
if [ \"$$simit_failed\" -ne 0 ]; then\n\
  printf 'FAIL-CLOSED: one or more checks failed in single-pass run\\n' >&2\n\
  exit 1\n\
fi",
                );
                combined = combined.command(script);
            }
            steps = vec![combined];
        } else {
            steps = vec![
                Step::new("cargo-ci", image)
                    .commands(steps.into_iter().flat_map(|step| step.commands)),
            ];
        }
    } else if options.single_pass {
        // In non-combined Crow mode, run independent checks even if a sibling
        // fails, while keeping setup steps fail-fast prerequisites.
        let mut setup_names = Vec::new();
        for step in &mut steps {
            if matches!(step.name.as_str(), "nix-config" | "project-setup") {
                setup_names.push(step.name.clone());
                continue;
            }
            if !setup_names.is_empty() && step.depends_on.is_empty() {
                step.depends_on.clone_from(&setup_names);
            }
            if step.when.is_empty() {
                let mut cond = BTreeMap::new();
                cond.insert("status".to_owned(), json!(["success", "failure"]));
                step.when.push(cond);
            }
        }
    }
    if runtime == Runtime::Cargo {
        for step in &mut steps {
            cargo_environment(step, config);
            if step.name != "cargo-msrv" {
                pin_container_toolchain(step);
            }
        }
    }
    apply_step_runner_labels(&mut steps, step_runners);
    add_environment(&mut steps, options, config.cargo_home.as_deref());
    if runtime == Runtime::Nix {
        add_nix_environment(&mut steps);
    }
    for secret in &options.required_secrets {
        for step in &mut steps {
            step.environment
                .insert(secret.clone(), json!({ "from_secret": secret }));
        }
    }

    Workflow {
        name: "build".to_owned(),
        labels: labels(config, &runners.ci),
        platform: config.platform.clone(),
        when: build_triggers(config),
        skip_clone: config.skip_clone.then_some(true),
        variables: config.variables.clone(),
        workspace: config.workspace_base.as_ref().map(|base| Workspace {
            base: base.clone(),
            path: "src/${CI_REPO}".to_owned(),
        }),
        steps,
    }
}

fn cargo_environment(step: &mut Step, config: &CrowCiConfig) {
    if config.strip_ci_debug {
        for key in [
            "CARGO_INCREMENTAL",
            "CARGO_PROFILE_DEV_DEBUG",
            "CARGO_PROFILE_TEST_DEBUG",
        ] {
            step.environment.insert(key.to_owned(), json!("0"));
        }
    }
    if let Some(jobs) = config.build_jobs {
        step.environment
            .insert("CARGO_BUILD_JOBS".to_owned(), json!(jobs.to_string()));
    }
    if let Some(cache) = &config.sccache
        && cache.enabled
        && (step.name == "cargo-ci"
            || step.name.starts_with("cargo-test")
            || step.name.starts_with("cargo-nextest")
            || step.name.starts_with("cargo-clippy")
            || matches!(
                step.name.as_str(),
                "cargo-msrv"
                    | STEP_CARGO_DOC
                    | STEP_SELF_CHECK
                    | "release-self-check"
                    | ci::STEP_PROJECT_CHECK
                    | "project-check-push"
                    | "project-check-pr"
            ))
    {
        step.environment.extend(
            cache
                .env
                .iter()
                .map(|(key, value)| (key.clone(), json!(value))),
        );
        step.environment
            .insert("RUSTC_WRAPPER".to_owned(), json!("sccache"));
        if let Some(secret) = &cache.secret {
            step.environment
                .insert(secret.clone(), json!({ "from_secret": secret }));
        }
        step.commands.insert(0, SCCACHE_PROBE.to_owned());
        step.commands.push(SCCACHE_STATS.to_owned());
    }
}

// Ignore repository rust-toolchain overrides in CI, without overriding the
// operator's explicit toolchain. Crow expands dollars before running the shell.
pub(super) const PIN_CONTAINER_TOOLCHAIN: &str = r#"if [ -n "$${CI:-}" ] && [ -z "$${RUSTUP_TOOLCHAIN:-}" ] && command -v rustup >/dev/null 2>&1; then RUSTUP_TOOLCHAIN=$$(rustup default) || exit $$?; export RUSTUP_TOOLCHAIN="$${RUSTUP_TOOLCHAIN%% *}"; fi"#;

fn pin_container_toolchain(step: &mut Step) {
    step.commands.insert(0, PIN_CONTAINER_TOOLCHAIN.to_owned());
}

fn with_rust_component(component: &str, command: &str) -> String {
    // The official Rust image uses rustup's minimal profile.
    let probe = if component == "clippy" {
        "cargo clippy"
    } else {
        component
    };
    format!("{probe} --version >/dev/null 2>&1 || rustup component add {component}\n{command}")
}

pub(crate) fn manual_gate_files(
    config: &CrowCiConfig,
    runtime: Runtime,
    package: &Package,
    runner: &ResolvedRunner,
    gates: &[crate::config::RequiredGate],
) -> Result<Vec<GeneratedFile>> {
    use crate::config::GateRuntime;

    gates
        .iter()
        .map(|gate| {
            let name = format!("manual-{}", ci::sanitize_gate_id(&gate.id));
            let runtime = match gate.runtime {
                Some(GateRuntime::Cargo) => Runtime::Cargo,
                Some(GateRuntime::Nix) => Runtime::Nix,
                Some(GateRuntime::Shell) | None => runtime,
            };
            let image = match runtime {
                Runtime::Cargo => config
                    .image
                    .clone()
                    .unwrap_or_else(|| ci::rust_container(package)),
                Runtime::Nix => config
                    .nix_image
                    .clone()
                    .unwrap_or_else(|| DEFAULT_CROW_NIX_IMAGE.to_owned()),
            };
            // Use short flags and integer seconds so both GNU and BusyBox timeout accept it.
            let timeout_seconds = gate.timeout_minutes.saturating_mul(60);
            let command = format!(
                "timeout -s TERM -k 30 {timeout_seconds} sh -ec {}",
                shell_quote(&gate.run)
            );
            let mut step = step(&name, &image, command.replace('$', "$$"));
            if runtime == Runtime::Nix {
                add_nix_environment(std::slice::from_mut(&mut step));
            } else {
                step.environment.insert(
                    "CARGO_HOME".to_owned(),
                    json!(config.cargo_home.as_deref().unwrap_or("/tmp/.cargo")),
                );
                pin_container_toolchain(&mut step);
            }
            step.environment.extend(
                gate.env
                    .iter()
                    .map(|(key, value)| (key.clone(), json!(value.replace('$', "$$")))),
            );
            if let Some(secret) = &gate.secret {
                step = step.secret(secret);
            }
            let relative_path = crow_path(&name, None, config.format);
            let workflow = Workflow {
                name,
                labels: labels(config, runner),
                platform: config.platform.clone(),
                when: vec![condition("event", "manual")],
                skip_clone: config.skip_clone.then_some(true),
                variables: config.variables.clone(),
                workspace: config.workspace_base.as_ref().map(|base| Workspace {
                    base: base.clone(),
                    path: "src/${CI_REPO}".to_owned(),
                }),
                steps: vec![step],
            };
            Ok(GeneratedFile {
                relative_path,
                content: render_workflow(workflow, config.format)?,
            })
        })
        .collect()
}

fn build_triggers(config: &CrowCiConfig) -> Vec<BTreeMap<String, Value>> {
    let mut triggers = vec![
        push_to_maintained_branches(),
        condition("event", "pull_request"),
    ];
    let mut paths = BTreeMap::new();
    for (key, patterns) in [
        ("include", &config.paths_include),
        ("exclude", &config.paths_exclude),
    ] {
        if !patterns.is_empty() {
            paths.insert(key, patterns);
        }
    }
    if !paths.is_empty() {
        for trigger in &mut triggers {
            trigger.insert("path".to_owned(), json!(paths));
        }
    }
    triggers
}

fn publish_workflow(
    config: &CrowCiConfig,
    runtime: Runtime,
    package: &Package,
    image: &str,
    options: &CiOptions,
) -> Workflow {
    let prefix = command_prefix(runtime);
    let mut publish = Step::new("publish", image)
        .command(format!(
            "{prefix}cargo publish --dry-run{}",
            ci::package_selector(package, options)
        ))
        .command(format!(
            "{prefix}cargo publish{}",
            ci::package_selector(package, options)
        ));
    for secret in &options.required_secrets {
        publish = publish.secret(secret);
    }
    if runtime == Runtime::Cargo {
        pin_container_toolchain(&mut publish);
    }
    Workflow {
        name: "publish-crate".to_owned(),
        labels: labels(
            config,
            &ResolvedRunner::literal("crow-default").expect("literal label"),
        ),
        platform: config.platform.clone(),
        when: vec![condition("event", "manual"), condition("event", "tag")],
        skip_clone: config.skip_clone.then_some(true),
        variables: config.variables.clone(),
        workspace: None,
        steps: vec![publish],
    }
}

fn artifacts_workflow(
    config: &CrowCiConfig,
    runtime: Runtime,
    package: &Package,
    image: &str,
    runners: &ResolvedCiRunners,
    options: &CiOptions,
) -> Workflow {
    let prefix = command_prefix(runtime);
    let build = if runtime == Runtime::Nix {
        format!("{prefix}nix build")
    } else {
        format!(
            "{prefix}cargo build --release --locked{}",
            ci::package_selector(package, options)
        )
    };
    let mut step = Step::new("build-release-artifacts", image)
        .command("test -n \"$${CI_COMMIT_TAG:-}\"")
        .command(build);
    for secret in &options.required_secrets {
        step = step.secret(secret);
    }
    if runtime == Runtime::Cargo {
        pin_container_toolchain(&mut step);
    }
    Workflow {
        name: "release-artifacts".to_owned(),
        labels: labels(config, &runners.release),
        platform: config.platform.clone(),
        when: vec![condition("event", "tag")],
        skip_clone: config.skip_clone.then_some(true),
        variables: config.variables.clone(),
        workspace: None,
        steps: vec![step],
    }
}

fn image_for(request: &FilesRequest<'_>) -> String {
    match request.runtime {
        Runtime::Cargo => request
            .crow
            .image
            .clone()
            .unwrap_or_else(|| ci::rust_container(request.package)),
        Runtime::Nix => nix_image(request.crow),
    }
}

fn command_prefix(runtime: Runtime) -> &'static str {
    match runtime {
        Runtime::Cargo => "",
        Runtime::Nix => "nix develop -c ",
    }
}

fn step(name: impl Into<String>, image: &str, command: String) -> Step {
    Step::new(name, image).command(command)
}

fn condition(key: &str, value: &str) -> BTreeMap<String, Value> {
    let mut condition = BTreeMap::new();
    condition.insert(key.to_owned(), Value::String(value.to_owned()));
    condition
}

/// Push pipelines run only for the default branch and the fleet updater's
/// maintenance refs; pull request pipelines gate every other branch, so a
/// branch push would only duplicate them.
// ponytail: matches the default `rollout.maintenanceRefPrefix`; a profile with
// another prefix gets PR pipelines only on its maintenance refs.
fn push_to_maintained_branches() -> BTreeMap<String, Value> {
    let mut when = condition("event", "push");
    let maintenance = format!(
        "{}**",
        crate::commands::projects_update::schema::maintenance_prefix()
    );
    when.insert(
        "branch".to_owned(),
        json!(["${CI_REPO_DEFAULT_BRANCH}", maintenance]),
    );
    when
}

fn conditions(entries: &[(&str, &str)]) -> BTreeMap<String, Value> {
    entries
        .iter()
        .map(|(key, value)| ((*key).to_owned(), Value::String((*value).to_owned())))
        .collect()
}

fn labels(config: &CrowCiConfig, runner: &ResolvedRunner) -> BTreeMap<String, String> {
    let mut labels = config.labels.clone();
    if labels.is_empty() {
        labels.insert("platform".to_owned(), "linux/amd64".to_owned());
    }
    for label in &runner.labels {
        if let Some((key, value)) = label.split_once('=') {
            labels.insert(key.to_owned(), value.to_owned());
        } else if !labels.contains_key("agent") && label != "crow-default" {
            labels.insert("agent".to_owned(), label.to_owned());
        }
    }
    labels
}

fn add_environment(steps: &mut [Step], options: &CiOptions, cargo_home: Option<&str>) {
    for step in steps {
        for (key, value) in &options.extra_env {
            step.environment
                .insert(key.clone(), Value::String(value.clone()));
        }
        step.environment
            .entry("CARGO_HOME".to_owned())
            .or_insert_with(|| json!(cargo_home.unwrap_or("/tmp/.cargo")));
    }
}

fn add_nix_environment(steps: &mut [Step]) {
    for step in steps {
        step.environment.insert(
            "NIX_CONFIG".to_owned(),
            Value::String("experimental-features = nix-command flakes".to_owned()),
        );
    }
}

fn apply_step_runner_labels(steps: &mut [Step], runners: &BTreeMap<String, ResolvedRunner>) {
    for step in steps {
        let Some(runner) = ci::step_runner_override(runners, &step.name) else {
            continue;
        };
        for label in &runner.labels {
            if let Some((key, value)) = label.split_once('=') {
                step.environment.insert(
                    format!("SIMIT_RUNNER_{}", key.to_ascii_uppercase()),
                    Value::String(value.to_owned()),
                );
            }
        }
    }
}

/// Crow keys commit statuses by workflow name, so package-scoped workflows
/// carry the package in their name as well as their file name.
fn workflow_name(stem: &str, suffix: Option<&str>) -> String {
    match suffix {
        Some(suffix) => format!("{stem}-{suffix}"),
        None => stem.to_owned(),
    }
}

fn named(mut workflow: Workflow, stem: &str, suffix: Option<&str>) -> Workflow {
    workflow.name = workflow_name(stem, suffix);
    workflow
}

fn crow_path(stem: &str, suffix: Option<&str>, format: CrowWorkflowFormat) -> PathBuf {
    let name = workflow_name(stem, suffix);
    let extension = match format {
        CrowWorkflowFormat::Yaml => "yaml",
        CrowWorkflowFormat::Jsonnet => "jsonnet",
    };
    PathBuf::from(".crow").join(format!("{name}.{extension}"))
}

fn render_workflow(workflow: impl Serialize, format: CrowWorkflowFormat) -> Result<String> {
    let yaml = serde_yaml::to_string(&workflow).context("serializing Crow workflow")?;
    match format {
        CrowWorkflowFormat::Yaml => Ok(format!("{}\n{}", ci::GENERATED_WORKFLOW_MARKER, yaml)),
        CrowWorkflowFormat::Jsonnet => {
            let value: Value =
                serde_yaml::from_str(&yaml).context("converting Crow workflow to Jsonnet")?;
            Ok(format!(
                "// {}\n{}\n",
                ci::GENERATED_WORKFLOW_MARKER.trim_start_matches('#').trim(),
                serde_json::to_string_pretty(&value).context("serializing Crow Jsonnet")?
            ))
        }
    }
}

pub fn codeberg_pages_file(
    format: CrowWorkflowFormat,
    config: &CrowCiConfig,
    runner: &ResolvedRunner,
    pages: &ci::CodebergPagesOptions,
) -> Result<GeneratedFile> {
    let image = nix_image(config);
    let mut deploy = Step::new("deploy-pages", &image);
    for setup in &pages.extra_setup {
        deploy = deploy.command(setup.clone());
    }
    deploy = deploy
        .command(format!(
            "nix build .#{} --out-link result",
            pages.site_output
        ))
        .command("test -d result".to_owned())
        .command(format!("nix run .#{}", pages.deploy_app))
        .secret(&pages.token_secret);
    if let Some(domain) = &pages.canonical_domain {
        deploy = deploy.command(format!(
            "test \"$(cat result/.domains 2>/dev/null || true)\" = {}",
            shell_quote(domain)
        ));
    }
    let workflow = Workflow {
        name: "pages".to_owned(),
        labels: labels(config, runner),
        platform: config.platform.clone(),
        when: vec![conditions(&[
            ("event", "push"),
            ("branch", &pages.source_branch),
        ])],
        skip_clone: config.skip_clone.then_some(true),
        variables: config.variables.clone(),
        workspace: None,
        steps: vec![deploy],
    };
    Ok(GeneratedFile {
        relative_path: crow_path("pages", None, format),
        content: render_workflow(workflow, format)?,
    })
}

pub fn vscode_extension_file(
    format: CrowWorkflowFormat,
    config: &CrowCiConfig,
    runner: &ResolvedRunner,
    vscode: &crate::config::ResolvedVscode,
) -> Result<GeneratedFile> {
    let image = nix_image(config);
    let mut publish = Step::new("publish-vscode-extension", &image)
        .commands(vscode.prepublish_commands.clone())
        .command(vscode.package_command.clone())
        .secret(&vscode.vsce_pat_secret)
        .secret(&vscode.ovsx_pat_secret);
    if let Some(package) = &vscode.cargo_package {
        publish = publish.command(format!("cargo build -p {package}"));
    }
    let workflow = Workflow {
        name: "publish-vscode-extension".to_owned(),
        labels: labels(config, runner),
        platform: config.platform.clone(),
        when: vec![condition("event", "tag")],
        skip_clone: config.skip_clone.then_some(true),
        variables: config.variables.clone(),
        workspace: None,
        steps: vec![publish],
    };
    Ok(GeneratedFile {
        relative_path: crow_path("publish-vscode-extension", None, format),
        content: render_workflow(workflow, format)?,
    })
}

pub fn jetbrains_plugin_file(
    format: CrowWorkflowFormat,
    config: &CrowCiConfig,
    runner: &ResolvedRunner,
    jetbrains: &crate::config::ResolvedJetbrains,
) -> Result<GeneratedFile> {
    let image = nix_image(config);
    let mut publish = Step::new("publish-jetbrains-plugin", &image)
        .commands(jetbrains.prepublish_commands.clone())
        .command(format!(
            "test -f {}",
            shell_quote(&jetbrains.package_installable)
        ))
        .secret(&jetbrains.marketplace_token_secret)
        .secret(&jetbrains.certificate_chain_secret)
        .secret(&jetbrains.private_key_secret)
        .secret(&jetbrains.private_key_password_secret);
    if let Some(package) = &jetbrains.cargo_package {
        publish = publish.command(format!("cargo build -p {package}"));
    }
    let workflow = Workflow {
        name: "publish-jetbrains-plugin".to_owned(),
        labels: labels(config, runner),
        platform: config.platform.clone(),
        when: vec![condition("event", "tag")],
        skip_clone: config.skip_clone.then_some(true),
        variables: config.variables.clone(),
        workspace: None,
        steps: vec![publish],
    };
    Ok(GeneratedFile {
        relative_path: crow_path("publish-jetbrains-plugin", None, format),
        content: render_workflow(workflow, format)?,
    })
}

pub fn python_ci_file(
    format: CrowWorkflowFormat,
    config: &CrowCiConfig,
    runner: &ResolvedRunner,
    options: &CiOptions,
    check_outputs: &[String],
    components: &[crate::config::CiComponent],
) -> Result<GeneratedFile> {
    config.validate_runtime(Runtime::Nix)?;
    if options.format_all_rust_files {
        bail!("[ci].format_all_rust_files requires runtime = \"cargo\"");
    }
    if options.independent_lanes {
        bail!("independent_lanes requires GitHub Actions Rust/Nix CI");
    }
    if options.check_command.is_some() || options.with_nix_cargo_cache || !options.nix_flake_check {
        bail!(
            "check_command, with_nix_cargo_cache and nix_flake_check=false require Rust language CI"
        );
    }
    let image = nix_image(config);
    let selected = |component| components.is_empty() || components.contains(&component);
    let mut steps = Vec::new();
    if !options.extra_setup.is_empty() {
        steps.push(Step::new("project-setup", &image).commands(options.extra_setup.clone()));
    }
    if selected(crate::config::CiComponent::FlakeWiring) {
        steps.push(step("flake-wiring", &image, super::flake_wiring_check()));
    }
    if selected(crate::config::CiComponent::FlakeEvaluation) {
        steps.push(step(
            "flake-check",
            &image,
            "nix flake check --no-build".to_owned(),
        ));
    }
    if selected(crate::config::CiComponent::Checks) {
        let checks = if check_outputs.is_empty() {
            vec![
                "offline-tests".to_owned(),
                "typecheck".to_owned(),
                "formatting".to_owned(),
            ]
        } else {
            check_outputs.to_vec()
        };
        for check in checks {
            steps.push(step(
                format!("check-{check}"),
                &image,
                format!("nix build .#checks.x86_64-linux.{check}"),
            ));
        }
    }
    apply_common_options(&mut steps, options);
    add_nix_environment(&mut steps);
    let workflow = Workflow {
        name: "ci".to_owned(),
        labels: labels(config, runner),
        platform: config.platform.clone(),
        when: build_triggers(config),
        skip_clone: config.skip_clone.then_some(true),
        variables: config.variables.clone(),
        workspace: config.workspace_base.as_ref().map(|base| Workspace {
            base: base.clone(),
            path: "src/${CI_REPO}".to_owned(),
        }),
        steps,
    };
    Ok(GeneratedFile {
        relative_path: crow_path("ci", None, format),
        content: render_workflow(workflow, format)?,
    })
}

/// Crow's default clone plugin; any tag of this image keeps clone credentials.
const CROW_CLONE_PLUGIN: &str = "codefloe.com/crow-plugins/clone:1.2.3";

/// Nix-only Crow CI for a flake without Cargo or Python metadata: evaluate the
/// flake, then realize each `[ci].nix_builds` installable from the locked inputs.
/// Builds read Git objects, never LFS content, so the clone skips the LFS fetch.
pub fn nix_flake_ci_file(
    format: CrowWorkflowFormat,
    config: &CrowCiConfig,
    runner: &ResolvedRunner,
    nix_builds: &[String],
    components: &[crate::config::CiComponent],
) -> Result<GeneratedFile> {
    use crate::config::CiComponent;
    config.validate_runtime(Runtime::Nix)?;
    let image = nix_image(config);
    let selected = |component| components.contains(&component);
    let mut steps = Vec::new();
    if selected(CiComponent::FlakeWiring) {
        steps.push(step("flake-wiring", &image, super::flake_wiring_check()));
    }
    if components.is_empty()
        || selected(CiComponent::FlakeEvaluation)
        || selected(CiComponent::Checks)
    {
        // Steps do not share a Nix store, so by default the declared builds
        // replace a second realization of every check; an explicit `checks`
        // component still builds them.
        let no_build = if components.is_empty() {
            !nix_builds.is_empty()
        } else {
            !selected(CiComponent::Checks)
        };
        steps.push(step(
            "flake-check",
            &image,
            format!(
                "nix flake check --no-update-lock-file{}",
                if no_build { " --no-build" } else { "" }
            ),
        ));
    }
    let installables = nix_builds.iter().map(String::as_str).collect::<Vec<_>>();
    for (installable, name) in installables.iter().zip(qualify_job_names(
        &installables,
        &["flake-check", "flake-wiring"],
    )) {
        steps.push(step(
            name,
            &image,
            format!(
                "nix build {} --no-link --print-build-logs --no-update-lock-file",
                shell_quote(installable)
            ),
        ));
    }
    if steps.is_empty() {
        bail!("Crow Nix-only CI requires [ci].nix_builds or a flake check");
    }
    add_nix_environment(&mut steps);
    let workflow = WorkflowWithClone {
        workflow: Workflow {
            name: "ci".to_owned(),
            labels: labels(config, runner),
            platform: config.platform.clone(),
            when: build_triggers(config),
            skip_clone: config.skip_clone.then_some(true),
            variables: config.variables.clone(),
            workspace: config.workspace_base.as_ref().map(|base| Workspace {
                base: base.clone(),
                path: "src/${CI_REPO}".to_owned(),
            }),
            steps,
        },
        // Full history like the implicit clone (Nix rejects shallow flakes),
        // without the default LFS fetch.
        clone: (!config.skip_clone).then(|| clone_step(0)),
    };
    Ok(GeneratedFile {
        relative_path: crow_path("ci", None, format),
        content: render_workflow(workflow, format)?,
    })
}

pub fn python_publish_file(
    format: CrowWorkflowFormat,
    config: &CrowCiConfig,
    runner: &ResolvedRunner,
    options: &CiOptions,
) -> Result<GeneratedFile> {
    pypi_publish_file(
        format,
        config,
        runner,
        options,
        &[
            "nix develop -c uv build".to_owned(),
            "nix develop -c uv publish".to_owned(),
        ],
    )
}

pub fn maturin_publish_file(
    format: CrowWorkflowFormat,
    config: &CrowCiConfig,
    runner: &ResolvedRunner,
    options: &CiOptions,
    pyproject_dir: &str,
) -> Result<GeneratedFile> {
    // Crow joins step commands into one shell script, so each `cd` runs in a
    // subshell; a bare prefix would compound into `<dir>/<dir>`.
    let in_dir = |command: &str| {
        if pyproject_dir == "." {
            command.to_owned()
        } else {
            format!("(cd {} && {command})", shell_quote(pyproject_dir))
        }
    };
    pypi_publish_file(
        format,
        config,
        runner,
        options,
        &[
            in_dir("nix develop -c maturin build --release --sdist"),
            in_dir("nix develop -c maturin publish --skip-existing"),
        ],
    )
}

fn pypi_publish_file(
    format: CrowWorkflowFormat,
    config: &CrowCiConfig,
    runner: &ResolvedRunner,
    options: &CiOptions,
    build_commands: &[String],
) -> Result<GeneratedFile> {
    if options.pypi_trusted_publishing {
        bail!("PyPI trusted publishing requires GitHub Actions");
    }
    let image = nix_image(config);
    let mut publish = Step::new("publish-pypi", &image);
    for command in build_commands {
        publish = publish.command(command.clone());
    }
    let mut publish = publish.secret(&options.pypi_token_secret);
    apply_common_options(std::slice::from_mut(&mut publish), options);
    add_nix_environment(std::slice::from_mut(&mut publish));
    let workflow = Workflow {
        name: "publish-pypi".to_owned(),
        labels: labels(config, runner),
        platform: config.platform.clone(),
        when: vec![condition("event", "tag")],
        skip_clone: config.skip_clone.then_some(true),
        variables: config.variables.clone(),
        workspace: None,
        steps: vec![publish],
    };
    Ok(GeneratedFile {
        relative_path: crow_path("publish-pypi", None, format),
        content: render_workflow(workflow, format)?,
    })
}

fn nix_image(config: &CrowCiConfig) -> String {
    config
        .nix_image
        .clone()
        .or_else(|| config.image.clone())
        .unwrap_or_else(|| DEFAULT_CROW_NIX_IMAGE.to_owned())
}

fn apply_common_options(steps: &mut [Step], options: &CiOptions) {
    for step in steps {
        for (key, value) in &options.extra_env {
            step.environment
                .insert(key.clone(), Value::String(value.clone()));
        }
        for secret in &options.required_secrets {
            step.environment
                .insert(secret.clone(), json!({ "from_secret": secret }));
        }
    }
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// Default-branch push pipeline that realizes `nix_builds` and, with
/// `publish_attic`, runs the project's Attic push app with the token secret.
pub fn prebuild_file(
    format: CrowWorkflowFormat,
    config: &CrowCiConfig,
    nix_builds: &[String],
    prebuild: &PrebuildConfig,
    attic: Option<&AtticConfig>,
) -> Result<GeneratedFile> {
    let image = nix_image(config);
    let mut step = Step::new("prebuild", &image).command("mkdir -p .simit-prebuild");
    for (index, installable) in nix_builds.iter().enumerate() {
        step = step.command(format!(
            "nix build {} --out-link '.simit-prebuild/ci-{index}' --print-build-logs",
            shell_quote(installable)
        ));
    }
    if prebuild.publish_attic {
        let token_secret = attic
            .and_then(|attic| attic.token_secret.as_deref())
            .context("Crow prebuild Attic publication requires [release.attic].token_secret")?;
        let app = prebuild
            .attic_app
            .as_deref()
            .context("Crow prebuild Attic publication requires [prebuild].attic_app")?;
        // harbor-rs `mkAtticPush` reads ATTIC_TOKEN, whatever the Crow secret is named.
        step.environment.insert(
            "ATTIC_TOKEN".to_owned(),
            json!({ "from_secret": token_secret }),
        );
        step = step
            .command("test -n \"$${ATTIC_TOKEN:-}\"")
            .command(format!("nix run {}", shell_quote(app)));
    }
    add_nix_environment(std::slice::from_mut(&mut step));
    let workflow = Workflow {
        name: "prebuild".to_owned(),
        labels: labels(
            config,
            &ResolvedRunner {
                name: None,
                labels: Vec::new(),
            },
        ),
        platform: config.platform.clone(),
        when: vec![conditions(&[
            ("event", "push"),
            ("branch", "${CI_REPO_DEFAULT_BRANCH}"),
        ])],
        // The prebuild builds the checked-out flake, so it never skips the clone.
        skip_clone: None,
        variables: config.variables.clone(),
        workspace: None,
        steps: vec![step],
    };
    Ok(GeneratedFile {
        relative_path: crow_path("prebuild", None, format),
        content: render_workflow(workflow, format)?,
    })
}

// Parse Nix's own dry-run plan, preserving the selected outputs, not just ^out.
// Opaque paths and dynamic derivations fail closed in this opt-in mode.
const QUALIFICATION_TARGETS: &str = r#"plan:
let
  selected = builtins.fromJSON plan;
  target = entry:
    assert builtins.isAttrs entry && builtins.isString entry.drvPath;
    assert builtins.match "/nix/store/[0-9a-z]{32}-[A-Za-z0-9+._?=-]+[.]drv" entry.drvPath != null;
    assert builtins.isAttrs entry.outputs && entry.outputs != {};
    entry.drvPath + "^" + builtins.concatStringsSep "," (builtins.attrNames entry.outputs);
in
assert builtins.isList selected && selected != [];
builtins.concatStringsSep "\n" (map target selected) + "\n"
"#;

/// Secret-free workflows that qualify the flake, `[prebuild].qualify` and the
/// prebuild installables on pull requests and default-branch pushes. Each
/// command is its own workflow, `.crow/prebuild-qualify-<name>.*`, so every one
/// gets the repository timeout. Optional qualification controls bound and chain
/// these workflows without granting PRs publication secrets.
pub fn qualify_files(
    format: CrowWorkflowFormat,
    config: &CrowCiConfig,
    prebuild: &PrebuildConfig,
) -> Result<Vec<GeneratedFile>> {
    prebuild.validate_qualification()?;
    let image = nix_image(config);
    let installables = prebuild
        .qualify
        .iter()
        .chain(&prebuild.nix_builds)
        .map(String::as_str)
        .collect::<Vec<_>>();
    let mut jobs = vec![(
        "flake-check".to_owned(),
        "nix flake check --no-build --no-update-lock-file".to_owned(),
        None,
    )];
    for (installable, job) in installables
        .iter()
        .zip(qualify_job_names(&installables, &["flake-check"]))
    {
        jobs.push((
            job,
            format!(
                "nix build {} --no-link --print-build-logs --no-update-lock-file",
                shell_quote(installable)
            ),
            Some(*installable),
        ));
    }
    let mut files = Vec::new();
    let mut previous = Vec::<String>::new();
    for (job, mut command, installable) in jobs {
        // Flattening adds a workflow dependency, not a step dependency (which
        // cannot serialize separate Crow workflows).
        #[derive(Serialize)]
        struct QualificationWorkflow {
            #[serde(flatten)]
            workflow: Workflow,
            #[serde(skip_serializing_if = "Vec::is_empty")]
            depends_on: Vec<String>,
        }
        let mut lfs_command = "nix build --inputs-from . nixpkgs#git-lfs --no-link --no-update-lock-file --print-out-paths".to_owned();
        let mut frozen_command = "nix build --stdin --out-link \"$${evidence}/result\" --print-build-logs --no-update-lock-file".to_owned();
        for bounded in [&mut command, &mut lfs_command, &mut frozen_command] {
            if let Some(jobs) = prebuild.qualify_max_jobs {
                write!(bounded, " --max-jobs {jobs}").expect("write");
            }
            if let Some(cores) = prebuild.qualify_cores {
                write!(bounded, " --cores {cores}").expect("write");
            }
        }
        if prebuild.qualify_capture_results && installable.is_some() {
            command.push_str(" --json");
            frozen_command.push_str(" --json");
        }
        let timeout = prebuild
            .qualify_timeout_minutes
            .map(|minutes| format!("timeout --signal=TERM --kill-after=30s {minutes}m "))
            .unwrap_or_default();
        command = format!("{timeout}{command}");
        let mut preparation = String::new();
        if prebuild.qualify_split_evaluation && installable.is_some() {
            // Nix auto-applies --argstr only while traversing an attribute path.
            let parser = shell_quote(&format!(
                "{{ plan }}: {{ targets = ({QUALIFICATION_TARGETS}) plan; }}"
            ));
            let plan_command = command.trim_end_matches(" --json");
            preparation = format!(
                r#"{plan_command} --dry-run --json > "$${{evidence}}/plan.json"
{timeout}nix eval --raw --expr {parser} --argstr plan "$(cat "$${{evidence}}/plan.json")" targets > "$${{evidence}}/targets.txt"
root_parent="$${{NIX_STATE_DIR:-/nix/var/nix}}/gcroots/per-user/$(id -un)"
mkdir -p "$${{root_parent}}" "$${{evidence}}/roots"
gcroot="$(mktemp -d "$${{root_parent}}/simit-{job}.XXXXXX")"
index=0
while IFS= read -r target; do
  index=$((index + 1))
  ln -s "$${{target%%^*}}" "$${{evidence}}/roots/$${{index}}"
  ln -s "$${{PWD}}/$${{evidence}}/roots/$${{index}}" "$${{gcroot}}/$${{index}}"
done < "$${{evidence}}/targets.txt"
"#
            );
            command = format!("{timeout}{frozen_command} < \"$${{evidence}}/targets.txt\"");
        }
        if prebuild.qualify_capture_results {
            let installable = shell_quote(&serde_json::to_string(&installable)?);
            command = format!(
                r#"set -eu
mkdir -p .simit-qualification
evidence="$(mktemp -d '.simit-qualification/{job}.XXXXXX')"
source_commit="$(git rev-parse HEAD)"
lock_sha256="$(sha256sum flake.lock)"
lock_sha256="$${{lock_sha256%% *}}"
installable={installable}
memory_snapshot() (
  printf 'simit.crow-memory.v1 %s\n' "$1"
  member=""
  if test -r /proc/self/cgroup; then
    while IFS=: read -r hierarchy controllers membership; do
      printf '%s:%s:%s\n' "$${{hierarchy}}" "$${{controllers}}" "$${{membership}}"
      if test "$${{hierarchy}}" = 0 && test -z "$${{controllers}}"; then member="$${{membership}}"; fi
    done < /proc/self/cgroup
  fi
  memory_dir="/sys/fs/cgroup$${{member%/}}"
  scope=membership
  # ponytail: fallback may aggregate workloads; resolve mountinfo if attribution needs it.
  if test -z "$${{member}}" || ! test -r "$${{memory_dir}}/memory.events"; then
    memory_dir=/sys/fs/cgroup
    scope=mount-root-fallback
  fi
  printf 'cgroup=%s\nscope=%s\n' "$${{memory_dir}}" "$${{scope}}"
  for metric in memory.max memory.high memory.current memory.peak memory.swap.max memory.swap.current memory.events memory.events.local; do
    printf '%s:\n' "$${{metric}}"
    if test -r "$${{memory_dir}}/$${{metric}}"; then
      cat "$${{memory_dir}}/$${{metric}}" || printf 'unavailable\n'
    else
      printf 'unavailable\n'
    fi
  done
)
trap 'status=$?; trap - EXIT; memory_snapshot after > "$${{evidence}}/memory-after.txt" || :; printf '\''{{"schema":"simit.crow-qualification.v1","source_commit":"%s","lock_sha256":"%s","installable":%s,"exit_status":%s}}\n'\'' "$${{source_commit}}" "$${{lock_sha256}}" "$${{installable}}" "$${{status}}"; for receipt in "$${{evidence}}/metadata.json" "$${{evidence}}/plan.json" "$${{evidence}}/result.json" "$${{evidence}}/memory-after.txt"; do if test -f "$${{receipt}}"; then cat "$${{receipt}}" || :; fi; done; exit "$${{status}}"' EXIT
# Print the baseline now: a hard kill skips the EXIT trap.
memory_snapshot before > "$${{evidence}}/memory-before.txt" || :
cat "$${{evidence}}/memory-before.txt" || :
# The clone container's LFS clean filter is not available in this step's image.
if git grep -q 'filter=lfs' HEAD -- '*.gitattributes'; then
  git_lfs="$({timeout}{lfs_command})"
  export PATH="$${{git_lfs}}/bin:$${{PATH}}"
  git lfs install --local
fi
source_status="$(git status --porcelain --untracked-files=no)"
if test -n "$${{source_status}}"; then
  printf '%s\n' "$${{source_status}}" >&2
  exit 1
fi
{timeout}nix flake metadata --json --no-update-lock-file > "$${{evidence}}/metadata.json"
{preparation}{command} > "$${{evidence}}/result.json""#
            );
        }
        let mut step = Step::new(job.clone(), &image).command(command);
        add_nix_environment(std::slice::from_mut(&mut step));
        let workflow = Workflow {
            name: format!("qualify-{job}"),
            labels: labels(
                config,
                &ResolvedRunner {
                    name: None,
                    labels: Vec::new(),
                },
            ),
            platform: config.platform.clone(),
            when: vec![
                condition("event", "pull_request"),
                conditions(&[("event", "push"), ("branch", "${CI_REPO_DEFAULT_BRANCH}")]),
            ],
            skip_clone: None,
            variables: config.variables.clone(),
            workspace: None,
            steps: vec![step],
        };
        let name = workflow.name.clone();
        let workflow = QualificationWorkflow {
            workflow,
            depends_on: previous,
        };
        previous = if prebuild.qualify_serial {
            vec![name]
        } else {
            Vec::new()
        };
        files.push(GeneratedFile {
            relative_path: crow_path(&format!("prebuild-qualify-{job}"), None, format),
            content: render_workflow(workflow, format)?,
        });
    }
    Ok(files)
}

/// Workflow names for the installables: the final attribute, e.g.
/// `.#checks.x86_64-linux.clippy` -> `clippy`, or the whole attribute path when
/// that is ambiguous, then a numeric suffix for repeated installables.
/// Unique step/job names for `installables`, avoiding the `reserved` names of
/// the generator's own steps.
fn qualify_job_names(installables: &[&str], reserved: &[&str]) -> Vec<String> {
    let slug = |text: &str| {
        let name = text
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() {
                    c.to_ascii_lowercase()
                } else {
                    '-'
                }
            })
            .collect::<String>();
        let name = name.trim_matches('-');
        if name.is_empty() {
            "installable".to_owned()
        } else {
            name.to_owned()
        }
    };
    let attribute = |installable: &str| -> String {
        installable
            .rsplit_once('#')
            .map_or(installable, |(_, attribute)| attribute)
            .to_owned()
    };
    let short = installables
        .iter()
        .map(|installable| {
            let attribute = attribute(installable);
            slug(attribute.rsplit('.').next().unwrap_or(&attribute))
        })
        .collect::<Vec<_>>();
    let mut seen = reserved
        .iter()
        .map(|name| (*name).to_owned())
        .collect::<std::collections::BTreeSet<_>>();
    installables
        .iter()
        .zip(&short)
        .map(|(installable, name)| {
            let ambiguous = reserved.contains(&name.as_str())
                || short.iter().filter(|other| *other == name).count() > 1;
            let base = if ambiguous {
                slug(&attribute(installable))
            } else {
                name.clone()
            };
            let mut job = base.clone();
            let mut suffix = 2;
            while !seen.insert(job.clone()) {
                job = format!("{base}-{suffix}");
                suffix += 1;
            }
            job
        })
        .collect()
}

pub fn release_file(
    format: CrowWorkflowFormat,
    config: &CrowCiConfig,
    inputs: &ReleaseWorkflowInputs<'_>,
) -> Result<GeneratedFile> {
    if !inputs.required_gates.is_empty() {
        bail!(
            "Crow release workflows do not support required gates; use an Actions release provider to enforce them"
        );
    }
    if !inputs.artifacts.extract.is_empty() {
        bail!(
            "Crow release workflows do not support [[release.artifacts.extract]]; use an Actions release provider to promote archive members"
        );
    }
    if !inputs.artifacts.platforms.is_empty() {
        bail!(
            "Crow release workflows build one system's release bundle, so they cannot serve [release.artifacts].platforms; drop it or use an Actions release provider for the per-system bundle matrix"
        );
    }
    if inputs.tag_prefix != crate::release_identity::TagPrefix::None {
        bail!(
            "Crow release workflows do not support prefixed tags; use an Actions release provider to enforce the configured prefix"
        );
    }
    if matches!(
        inputs.notes_source,
        Some(crate::config::ReleaseNotesSource::Git | crate::config::ReleaseNotesSource::Changelog)
    ) {
        bail!(
            "Crow release workflows do not support release notes; use an Actions release provider or explicitly select notes source none"
        );
    }
    if inputs.pypi.is_some()
        && inputs.publish.policy("pypi") != Some(crate::config::ReleasePublisherPolicy::Disabled)
    {
        bail!(
            "Crow release workflows do not support [release.pypi]; use an Actions release provider to publish the wheels"
        );
    }
    let image = nix_image(config);
    let mut build = Step::new("release", &image)
        .command("test -n \"$${CI_COMMIT_TAG:-}\"".to_owned())
        .command("test \"$${CI_COMMIT_TAG}\" = \"$${CI_COMMIT_TAG#v}\" || true".to_owned())
        .command("mkdir -p release".to_owned());
    if let Some(command) = &inputs.artifacts.supply_chain_command {
        build = build.command(command.clone());
    }
    for command in &inputs.artifacts.sbom_commands {
        build = build.command(command.clone());
    }
    for command in &inputs.artifacts.build_commands {
        build = build.command(command.clone());
    }
    for attr in inputs.artifacts.effective_nix_bundle_attrs() {
        build = build.command(format!("nix build .#{attr} --out-link release/{attr}"));
    }
    if let Some(attic) = inputs.attic {
        let token_secret = attic
            .token_secret
            .as_deref()
            .context("Crow Attic publication requires [release.attic].token_secret")?;
        if attic.result_links.is_empty() {
            bail!("Crow Attic publication requires [release.attic].result_links");
        }
        let paths = attic
            .result_links
            .iter()
            .map(|link| {
                let path =
                    if link.starts_with('/') || link.starts_with("./") || link.starts_with("../") {
                        link.clone()
                    } else {
                        format!("./{link}")
                    };
                shell_quote(&path)
            })
            .collect::<Vec<_>>()
            .join(" ");
        build = build
            .secret(token_secret)
            .command(format!("test -n \"$${{{token_secret}:-}}\""))
            .command(format!("nix path-info -r {paths} > attic-paths.txt"))
            .command("test -s attic-paths.txt".to_owned())
            .command("attic_config_root=\"$(mktemp -d)\"".to_owned())
            .command("trap 'rm -rf \"$attic_config_root\"' EXIT".to_owned())
            .command("install -d -m 0700 \"$attic_config_root/attic\"".to_owned())
            .command("attic_config=\"$attic_config_root/attic/config.toml\"".to_owned())
            .command("install -m 0600 /dev/null \"$attic_config\"".to_owned())
            .command(format!(
                "{{ printf '%s\\n' 'default-server = \"{}\"'; printf '%s\\n' '[servers.{}]'; printf '%s\\n' 'endpoint = \"{}\"'; printf 'token = \"%s\"\\n' \"$${{{token_secret}}}\"; }} > \"$attic_config\"",
                attic.cache, attic.cache, attic.url
            ))
            .command("test \"$(stat -c '%a' \"$attic_config\")\" = 600".to_owned())
            .command("attic=\"$(nix build --inputs-from . --no-link --print-out-paths nixpkgs#attic-client)\"".to_owned())
            .command("test -x \"$attic/bin/attic\"".to_owned())
            .command(format!(
                "XDG_CONFIG_HOME=\"$attic_config_root\" \"$attic/bin/attic\" push --stdin --no-closure --ignore-upstream-cache-filter {} < attic-paths.txt",
                attic.cache
            ));
    }
    if !inputs.artifacts.checksum_globs.is_empty() {
        build = build.command(format!(
            "(cd release && sha256sum {}) > release/SHA256SUMS.txt",
            inputs.artifacts.checksum_globs.join(" ")
        ));
    }
    if inputs.artifacts.sign {
        build = build.command(
            "minisign -Sm release/SHA256SUMS.txt -s \"$${MINISIGN_SECRET_KEY}\" -t \"$${CI_COMMIT_TAG}\""
                .to_owned(),
        );
        build = build.secret("MINISIGN_SECRET_KEY");
    }
    if let Some(release) = inputs.release {
        build = build
            .command(format!(
                "curl --fail --silent --show-error -X POST -H 'Authorization: token $${{{}}}' -H 'Content-Type: application/json' --data '{{\"tag_name\":\"$${{CI_COMMIT_TAG}}\",\"target_commitish\":\"{}\"}}' {}/repos/{}/releases",
                release.token_secret, release.target_branch, release.api_base, release.repo
            ))
            .secret(&release.token_secret);
    }
    add_nix_environment(std::slice::from_mut(&mut build));
    let workflow = Workflow {
        name: "release".to_owned(),
        labels: labels(
            config,
            &ResolvedRunner {
                name: None,
                labels: vec![inputs.runner.to_owned()],
            },
        ),
        platform: config.platform.clone(),
        when: vec![condition("event", "tag")],
        skip_clone: config.skip_clone.then_some(true),
        variables: config.variables.clone(),
        workspace: None,
        steps: vec![build],
    };
    Ok(GeneratedFile {
        relative_path: crow_path("release", None, format),
        content: render_workflow(workflow, format)?,
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn format_runner_preserves_legacy_override_and_prefers_new_key() {
        use super::*;
        let legacy = ResolvedRunner {
            name: Some("legacy".into()),
            labels: vec!["agent=legacy".into()],
        };
        let current = ResolvedRunner {
            name: Some("current".into()),
            labels: vec!["agent=current".into()],
        };
        let mut runners = BTreeMap::from([(STEP_CARGO_FMT.to_owned(), legacy.clone())]);
        assert_eq!(ci::step_runner_override(&runners, "format"), Some(&legacy));
        let mut steps = vec![Step::new("format", "nix")];
        apply_step_runner_labels(&mut steps, &runners);
        assert_eq!(steps[0].environment["SIMIT_RUNNER_AGENT"], "legacy");
        runners.insert("format".into(), current.clone());
        assert_eq!(ci::step_runner_override(&runners, "format"), Some(&current));
        assert_eq!(
            ci::step_runner_override(&runners, STEP_CARGO_FMT),
            Some(&legacy)
        );
    }

    use super::*;

    #[cfg(unix)]
    #[test]
    fn nested_maturin_publish_commands_each_enter_the_directory_once() {
        use std::os::unix::fs::PermissionsExt;
        let runner = ResolvedRunner::literal("crow").unwrap();
        let file = maturin_publish_file(
            CrowWorkflowFormat::Yaml,
            &CrowCiConfig::default(),
            &runner,
            &CiOptions::default(),
            "packages/demo",
        )
        .unwrap();
        let commands: Vec<&str> = file
            .content
            .lines()
            .filter_map(|line| line.trim().strip_prefix("- "))
            .filter(|line| line.contains("maturin"))
            .map(|line| line.trim_matches(['\'', '"']))
            .collect();
        assert_eq!(commands.len(), 2, "{}", file.content);
        // Run them as one script, as Crow does, with a stub `nix` that logs $PWD.
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(temp.path().join("packages/demo")).unwrap();
        let bin = temp.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        std::fs::write(bin.join("nix"), "#!/bin/sh\npwd >> \"$LOG\"\n").unwrap();
        std::fs::set_permissions(bin.join("nix"), std::fs::Permissions::from_mode(0o755)).unwrap();
        let log = temp.path().join("log");
        let status = std::process::Command::new("sh")
            .args(["-ec", &commands.join("\n")])
            .current_dir(temp.path())
            .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
            .env("LOG", &log)
            .status()
            .unwrap();
        assert!(status.success(), "{commands:?}");
        let dirs = std::fs::read_to_string(log).unwrap();
        assert_eq!(dirs.lines().count(), 2);
        assert!(
            dirs.lines().all(|dir| dir.ends_with("/packages/demo")),
            "{dirs}"
        );
    }

    #[test]
    fn uses_documented_default_image_for_nix_workflows() {
        assert_eq!(nix_image(&CrowCiConfig::default()), DEFAULT_CROW_NIX_IMAGE);
    }

    #[test]
    fn pages_build_creates_the_result_link_it_checks() {
        let runner = ResolvedRunner::literal("crow").unwrap();
        let pages = ci::CodebergPagesOptions {
            repo: "caniko/site".to_owned(),
            owner: "caniko".to_owned(),
            canonical_domain: None,
            site_output: "site".to_owned(),
            token_secret: "CODEBERG_TOKEN".to_owned(),
            source_branch: "trunk".to_owned(),
            deploy_app: "deploy-pages".to_owned(),
            extra_setup: Vec::new(),
        };
        let file = codeberg_pages_file(
            CrowWorkflowFormat::Yaml,
            &CrowCiConfig::default(),
            &runner,
            &pages,
        )
        .unwrap();
        assert!(file.content.contains("nix build .#site --out-link result"));
        assert!(!file.content.contains("nix build .#site --no-link\n"));
    }

    #[test]
    fn qualify_job_names_disambiguate_shared_final_attributes() {
        let names = qualify_job_names(
            &[
                ".#checks.x86_64-linux.test",
                ".#checks.aarch64-linux.test",
                ".#packages.x86_64-linux.server",
                ".#flake-check",
                ".#packages.x86_64-linux.server",
            ],
            &["flake-check"],
        );
        assert_eq!(
            names,
            [
                "checks-x86-64-linux-test",
                "checks-aarch64-linux-test",
                "packages-x86-64-linux-server",
                "flake-check-2",
                "packages-x86-64-linux-server-2",
            ]
        );
        assert_eq!(qualify_job_names(&[".#docs"], &["flake-check"]), ["docs"]);
        assert_eq!(
            qualify_job_names(
                &[".#checks.x86_64-linux.flake-wiring"],
                &["flake-check", "flake-wiring"],
            ),
            ["checks-x86-64-linux-flake-wiring"]
        );
    }

    #[test]
    fn renders_native_secret_and_jsonnet_markers() {
        let workflow = Workflow {
            name: "test".to_owned(),
            labels: BTreeMap::from([(String::from("agent"), String::from("crow"))]),
            platform: Some("linux/amd64".to_owned()),
            when: vec![condition("event", "push")],
            skip_clone: None,
            variables: BTreeMap::new(),
            workspace: None,
            steps: vec![
                Step::new("publish", "rust:bookworm")
                    .secret("TOKEN")
                    .command("echo $${TOKEN}".to_owned()),
            ],
        };
        let yaml = render_workflow(workflow, CrowWorkflowFormat::Yaml).unwrap();
        assert!(yaml.starts_with(ci::GENERATED_WORKFLOW_MARKER));
        assert!(yaml.contains("from_secret: TOKEN"));
        assert!(yaml.contains("$${TOKEN}"));

        let jsonnet = render_workflow(
            Workflow {
                name: "test".to_owned(),
                labels: BTreeMap::new(),
                platform: None,
                when: Vec::new(),
                skip_clone: None,
                variables: BTreeMap::new(),
                workspace: None,
                steps: Vec::new(),
            },
            CrowWorkflowFormat::Jsonnet,
        )
        .unwrap();
        assert!(jsonnet.starts_with("// Generated by simit."));
    }

    fn crow_release_inputs<'a>(
        artifacts: &'a crate::config::ArtifactsConfig,
        publish: &'a crate::config::ReleasePublishConfig,
    ) -> ReleaseWorkflowInputs<'a> {
        use crate::config::ReleasePublisherEnforcement;
        ReleaseWorkflowInputs {
            platform: crate::cli::Platform::Forgejo,
            runner: "crow",
            preinstalled_nix: true,
            publish_enforcement: ReleasePublisherEnforcement::Declared,
            publish,
            artifacts,
            prebuild: None,
            smoke_command: None,
            release: None,
            tag_prefix: crate::release_identity::TagPrefix::None,
            notes_source: None,
            required_gates: &[],
            attic: None,
            aur: None,
            copr: None,
            apt: None,
            homebrew: None,
            scoop: None,
            chocolatey: None,
            windows_signing: None,
            flatpak: None,
            winget: None,
            announce: None,
            pypi: None,
        }
    }

    #[test]
    fn release_rejects_extract_instead_of_ignoring_it() {
        use crate::config::{ArtifactsConfig, ExtractAssetConfig};
        let artifacts = ArtifactsConfig {
            extract: vec![ExtractAssetConfig {
                archive: "a.zip".to_owned(),
                member: "a.exe".to_owned(),
                asset: "a-copy.exe".to_owned(),
            }],
            ..ArtifactsConfig::default()
        };
        let publish = crate::config::ReleasePublishConfig::default();
        let inputs = crow_release_inputs(&artifacts, &publish);
        let err =
            release_file(CrowWorkflowFormat::Yaml, &CrowCiConfig::default(), &inputs).unwrap_err();
        assert!(
            err.to_string().contains("release.artifacts.extract"),
            "{err}"
        );
    }

    #[test]
    fn release_rejects_platform_matrix_instead_of_building_one_system() {
        use crate::config::{ArtifactsConfig, ReleasePlatform};
        let artifacts = ArtifactsConfig {
            prebuild_binaries: true,
            platforms: vec![ReleasePlatform::Linux, ReleasePlatform::Macos],
            ..ArtifactsConfig::default()
        };
        let publish = crate::config::ReleasePublishConfig::default();
        let inputs = crow_release_inputs(&artifacts, &publish);
        let err =
            release_file(CrowWorkflowFormat::Yaml, &CrowCiConfig::default(), &inputs).unwrap_err();
        assert!(
            err.to_string().contains("[release.artifacts].platforms"),
            "{err}"
        );

        // Explicit system_runners predate platforms and keep rendering.
        let artifacts = ArtifactsConfig {
            prebuild_binaries: true,
            system_runners: BTreeMap::from([(
                "x86_64-linux".to_owned(),
                "ubuntu-24.04".to_owned(),
            )]),
            ..ArtifactsConfig::default()
        };
        let inputs = crow_release_inputs(&artifacts, &publish);
        assert!(release_file(CrowWorkflowFormat::Yaml, &CrowCiConfig::default(), &inputs).is_ok());
    }
}
