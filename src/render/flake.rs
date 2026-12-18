use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Result, bail};

use crate::cli::FlakeTargetArg;
use crate::config::{FlakeBackend, FlakeComponent, FlakeConfig};
use crate::project::{GeneratedFile, Languages};
use crate::python;

mod harbor_contract;

pub use harbor_contract::{
    HARBOR_CONTRACT_JSON, HARBOR_CONTRACT_SCHEMA_JSON, HARBOR_GITLINK_REV, HARBOR_REF,
    HarborBreakingChange, HarborCiIntegrationContract, HarborCompatibilityPolicy,
    HarborComponentCatalog, HarborContract, HarborContractProfiles, HarborContractVersion,
    HarborDeprecationWindow, HarborFetchRequirements, HarborFlakeAudit, HarborFormatterContract,
    HarborInputAudit, HarborPrerequisite, HarborProfile, HarborPythonToolchain,
    HarborRustToolchain, HarborToolchains, audit_flake_harbor_contract, audit_harbor_input_url,
    harbor_contract, upgrade_harbor_input, validate_contract, validate_harbor_input_for_version,
};

/// Current canix Attic public key. Do NOT replace with the stale `uqr0...` key.
pub const CANIX_CACHE_KEY: &str = "canix:lPzPzKrmYqW5Rxa5r0uQWvCqD3S5nx0h2eCy7XD5JM8=";
/// Public binary cache served by the canix Attic instance.
pub const CANIX_CACHE_URL: &str = "https://attic.candee.baby/canix";
/// Upstream cache.nixos.org public key, advertised alongside the canix cache.
pub const NIXOS_CACHE_KEY: &str = "cache.nixos.org-1:6NCHdD59X431o0gWypbMrAURkbJ16ZPMQFGspcDShjY=";
/// Exact Harbor revision qualified on every required native component runner.
pub const HARBOR_REV: &str = "7d99eb50c52d0a941e2996b97c469b32a7657ef4";

const TREEFMT_INPUT: &str = "    treefmt-nix.url = \"github:numtide/treefmt-nix\";\n";
const GIT_HOOKS_INPUT: &str = "    git-hooks.url = \"github:cachix/git-hooks.nix\";\n";
const TREEFMT_OUTPUT: &str = "    treefmt-nix,\n";
const GIT_HOOKS_OUTPUT: &str = "    git-hooks,\n";
const HOOK_BINDINGS: &str = r#"      fmtToolchain = rs-harbor.lib.mkToolchain {inherit pkgs; toolchainProfile = "nightly";};
      treefmtEval = treefmt-nix.lib.evalModule pkgs (import ./nix/treefmt.nix { rustfmtPackage = fmtToolchain.rustToolchain; });
      pre-commit-check = git-hooks.lib.${system}.run {
        src = ./.;
        hooks = import ./nix/pre-commit.nix {
          inherit pkgs;
          treefmtWrapper = treefmtEval.config.build.wrapper;
          inherit rustToolchain;
        };
      };
"#;
const FORMATTER_OUTPUT: &str = "      formatter = treefmtEval.config.build.wrapper;\n";
const FORMATTING_CHECK: &str = "        formatting = treefmtEval.config.build.check self;\n";
const PRE_COMMIT_PACKAGE: &str = "          pre-commit\n";
const TREEFMT_SHELL_PACKAGE: &str = "          treefmtEval.config.build.wrapper\n";
const CARGO_AUDIT_PACKAGE: &str = "          cargo-audit\n";
const CARGO_DENY_PACKAGE: &str = "          cargo-deny\n";
const RELEASE_DEV_SHELL_PACKAGES: &str = r"          cargo-about
          cargo-audit
          cargo-cyclonedx
          cargo-deny
          cargo-llvm-cov
          cargo-sbom
          cosign
          file
          gnutar
          gzip
          jq
          minisign
          nodejs
          rpm
          debootstrap
          util-linux
          unzip
          zip
          reprepro
           taplo
";
const MATURIN_PACKAGE: &str = "          maturin\n";
const PRE_COMMIT_ENABLED_PACKAGES: &str = "        ] ++ pre-commit-check.enabledPackages;\n";
const SHELL_HOOK: &str = "        shellHook = pre-commit-check.shellHook;\n";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AuditTools {
    pub audit: bool,
    pub deny: bool,
    pub pyo3: bool,
}

pub fn files(
    languages: &Languages,
    rust_edition: &str,
    rust_version: Option<&str>,
    cross_targets: Option<&[FlakeTargetArg]>,
    audit_tools: AuditTools,
) -> Vec<GeneratedFile> {
    files_with_components(
        languages,
        rust_edition,
        rust_version,
        cross_targets,
        audit_tools,
        &[],
    )
}

pub fn files_with_components(
    languages: &Languages,
    rust_edition: &str,
    rust_version: Option<&str>,
    cross_targets: Option<&[FlakeTargetArg]>,
    audit_tools: AuditTools,
    components: &[FlakeComponent],
) -> Vec<GeneratedFile> {
    files_with_components_for_contract(
        languages,
        rust_edition,
        rust_version,
        cross_targets,
        audit_tools,
        components,
        HarborContractVersion::V1Inline,
    )
}

pub fn files_with_components_for_contract(
    languages: &Languages,
    rust_edition: &str,
    rust_version: Option<&str>,
    cross_targets: Option<&[FlakeTargetArg]>,
    audit_tools: AuditTools,
    components: &[FlakeComponent],
    contract: HarborContractVersion,
) -> Vec<GeneratedFile> {
    let flake_content = match cross_targets {
        Some(targets) => cross_template_with_msrv(targets, audit_tools, rust_version, contract),
        None => template(audit_tools, rust_version, contract),
    };
    let mut files = vec![
        GeneratedFile {
            relative_path: PathBuf::from("flake.nix"),
            content: flake_content,
        },
        GeneratedFile {
            relative_path: PathBuf::from("nix/treefmt.nix"),
            content: treefmt_nix(*languages, rust_edition),
        },
        GeneratedFile {
            relative_path: PathBuf::from("nix/pre-commit.nix"),
            content: pre_commit_nix(*languages, rust_version, audit_tools, components),
        },
    ];
    if let Some(version) = rust_version {
        files.push(GeneratedFile {
            relative_path: PathBuf::from("rust-toolchain-msrv.toml"),
            content: format!(
                "[toolchain]\nchannel = \"{}\"\nprofile = \"minimal\"\n",
                rust_overlay_version(version)
            ),
        });
    }
    files
}

pub fn print_files(files: &[GeneratedFile]) {
    for file in files {
        println!("--- {}", file.relative_path.display());
        print!("{}", file.content);
    }
}

pub fn print_existing_flake_note() {
    println!("--- existing flake patching note");
    println!(
        "Existing flake.nix files are patched only when simit can find safe anchors. If patching fails, apply the printed wiring manually."
    );
}

pub fn python_files(
    languages: &Languages,
    project: &python::Project,
    components: &[FlakeComponent],
) -> Vec<GeneratedFile> {
    python_files_for_contract(
        languages,
        project,
        components,
        HarborContractVersion::V1Inline,
    )
}

pub fn python_files_for_contract(
    languages: &Languages,
    project: &python::Project,
    components: &[FlakeComponent],
    contract: HarborContractVersion,
) -> Vec<GeneratedFile> {
    vec![
        GeneratedFile {
            relative_path: PathBuf::from("flake.nix"),
            content: python_template(project, contract),
        },
        GeneratedFile {
            relative_path: PathBuf::from("nix/treefmt.nix"),
            content: treefmt_nix(*languages, "2024"),
        },
        GeneratedFile {
            relative_path: PathBuf::from("nix/pre-commit.nix"),
            content: pre_commit_nix(*languages, None, AuditTools::default(), components),
        },
    ]
}

pub fn generic_files(languages: &Languages, components: &[FlakeComponent]) -> Vec<GeneratedFile> {
    vec![
        GeneratedFile {
            relative_path: PathBuf::from("flake.nix"),
            content: String::new(),
        },
        GeneratedFile {
            relative_path: PathBuf::from("nix/treefmt.nix"),
            content: treefmt_nix(*languages, "2024"),
        },
        GeneratedFile {
            relative_path: PathBuf::from("nix/pre-commit.nix"),
            content: pre_commit_nix(*languages, None, AuditTools::default(), components),
        },
    ]
}

/// Bare treefmtEval call shape predating the pinned rustfmtPackage contract.
const BARE_TREEFMT_CALL: &str = "(import ./nix/treefmt.nix)";
/// Pinned call shape threading the harbor nightly rustfmt into the module.
const PINNED_TREEFMT_CALL: &str =
    "(import ./nix/treefmt.nix { rustfmtPackage = fmtToolchain.rustToolchain; })";
/// Binding the pinned call depends on.
const FMT_TOOLCHAIN_BINDING: &str =
    "fmtToolchain = rs-harbor.lib.mkToolchain {inherit pkgs; toolchainProfile = \"nightly\";};";

fn fmt_toolchain_binding(content: &str, anchor: &str) -> Result<String> {
    use rnix::ast::{AttrpathValue, Expr};
    fn selector_tokens(function: &impl rnix::ast::AstNode) -> String {
        function
            .syntax()
            .descendants_with_tokens()
            .filter_map(rnix::NodeOrToken::into_token)
            .filter(|token| {
                !matches!(
                    token.kind(),
                    rnix::SyntaxKind::TOKEN_WHITESPACE | rnix::SyntaxKind::TOKEN_COMMENT
                )
            })
            .map(|token| token.text().to_owned())
            .collect()
    }
    let parsed = rnix::Root::parse(content);
    if !parsed.errors().is_empty() {
        bail!(patch_error(
            "Rust library binding",
            "cannot parse flake.nix to resolve the active Harbor toolchain"
        ));
    }
    let anchors: Vec<_> = parsed
        .syntax()
        .descendants()
        .filter_map(|node| {
            cast_nix_node::<AttrpathValue>(node.clone())
                .filter(|binding| {
                    binding
                        .attrpath()
                        .is_some_and(|path| path.to_string() == anchor)
                })
                .map(|_| node)
        })
        .collect();
    if anchors.len() != 1 {
        bail!(patch_error(
            "Rust library binding",
            "expected one wiring anchor to resolve the active Harbor toolchain"
        ));
    }
    // Resolve the lexical toolchain binding used beside the wiring anchor.
    // Comments, strings and differently named migration bindings cannot select it.
    for scope in anchors[0].ancestors().skip(1).filter(|node| {
        node.kind() == rnix::SyntaxKind::NODE_LET_IN
            || cast_nix_node::<rnix::ast::AttrSet>(node.clone())
                .is_some_and(|set| set.rec_token().is_some())
    }) {
        let bindings: Vec<_> = scope
            .children()
            .filter_map(cast_nix_node::<AttrpathValue>)
            .filter(|binding| {
                binding
                    .attrpath()
                    .is_some_and(|path| path.to_string() == "toolchain")
            })
            .collect();
        if bindings.is_empty() {
            if scope
                .children()
                .filter_map(cast_nix_node::<AttrpathValue>)
                .any(|binding| {
                    binding
                        .attrpath()
                        .is_some_and(|path| path.to_string() == "rustToolchain")
                })
            {
                // Older crane/overlay flakes already pin their own formatter
                // package. Reuse it rather than inventing a Harbor input.
                return Ok("fmtToolchain = {inherit rustToolchain;};".to_owned());
            }
            continue;
        }
        if bindings.len() != 1 {
            bail!(patch_error(
                "Rust library binding",
                "toolchain binding is ambiguous; wire the formatter toolchain explicitly"
            ));
        }
        let function = match bindings[0].value().and_then(unparen) {
            Some(Expr::Apply(call)) => call.lambda().and_then(unparen),
            _ => None,
        };
        if let Some(Expr::Select(function)) = function {
            let selector = selector_tokens(&function);
            for library in ["harbor.lib.rust", "harbor-rs.lib", "rs-harbor.lib"] {
                if selector == format!("{library}.mkToolchain") {
                    return Ok(FMT_TOOLCHAIN_BINDING.replace("rs-harbor.lib", library));
                }
            }
        }
        bail!(patch_error(
            "Rust library binding",
            "active toolchain is not a supported Harbor mkToolchain call; wire the formatter toolchain explicitly"
        ));
    }
    Err(patch_error(
        "Rust library binding",
        "no active Harbor toolchain binding found; wire the formatter toolchain explicitly",
    ))
}

/// Migrate an old-shape treefmtEval call site to the pinned rustfmtPackage
/// contract, inserting the fmtToolchain binding it depends on. Both edits
/// happen in memory; callers must only write the result when this returns
/// Ok, so a failure can never leave a half-migrated flake on disk.
///
/// The binding is inserted with the surrounding indentation immediately
/// before the first treefmtEval line, so canonically generated flakes keep
/// matching `HOOK_BINDINGS` verbatim and later ensures stay idempotent.
fn migrate_treefmt_call(patched: &mut String) -> Result<()> {
    if !patched.contains(BARE_TREEFMT_CALL) {
        return Ok(());
    }
    if !patched.contains("fmtToolchain =") {
        let call_pos = patched
            .find("treefmtEval = treefmt-nix.lib.evalModule pkgs (import ./nix/treefmt.nix)")
            .ok_or_else(|| {
                patch_error(
                    "treefmtEval call",
                    "expected a treefmtEval call site importing ./nix/treefmt.nix to anchor the fmtToolchain binding",
                )
            })?;
        let line_start = patched[..call_pos].rfind('\n').map_or(0, |i| i + 1);
        let indent: String = patched[line_start..call_pos]
            .chars()
            .take_while(|ch| ch.is_whitespace())
            .collect();
        let binding = fmt_toolchain_binding(patched, "treefmtEval")?;
        let binding = format!("{indent}{binding}\n");
        patched.insert_str(line_start, &binding);
    }
    *patched = patched.replace(BARE_TREEFMT_CALL, PINNED_TREEFMT_CALL);
    Ok(())
}

pub fn patch_existing(
    content: &str,
    audit_tools: AuditTools,
    needs_rustfmt_package: bool,
) -> Result<String> {
    let mut patched = content.to_owned();
    // Migrate the call site before checking wiring: the regenerated module
    // requires rustfmtPackage for Rust projects, so an untouched old flake
    // paired with a fresh module would break Nix evaluation.
    if needs_rustfmt_package {
        migrate_treefmt_call(&mut patched)?;
    }
    // Inserting HOOK_BINDINGS wholesale when a treefmtEval binding already
    // exists would duplicate the binding and break evaluation. A present
    // treefmtEval without its pre-commit-check companion is a hand-modified
    // state simit cannot complete safely: refuse with instructions instead.
    // Both checks are line-anchored so renamed bindings (e.g.
    // `dropped-pre-commit-check =`) do not count as present. This runs
    // before the early return so no path can write a lone treefmtEval.
    let has_treefmt_eval = patched
        .lines()
        .any(|line| line.trim_start().starts_with("treefmtEval ="));
    let has_pre_commit_check = patched
        .lines()
        .any(|line| line.trim_start().starts_with("pre-commit-check ="));
    if has_treefmt_eval && !has_pre_commit_check {
        bail!(patch_error(
            "pre-commit-check binding",
            "flake.nix defines treefmtEval but no pre-commit-check block; add the pre-commit-check binding from `simit init flake --print` next to treefmtEval",
        ));
    }
    if has_required_wiring_with_audit_tools(&patched, audit_tools) {
        return Ok(patched);
    }

    ensure_after_any_missing(
        &mut patched,
        TREEFMT_INPUT,
        &["treefmt-nix.url", "treefmt-nix = {"],
        "    flake-utils.url = \"github:numtide/flake-utils\";\n",
        "inputs.flake-utils.url",
        "treefmt-nix input must be inserted near flake inputs",
    )?;
    ensure_after_any_missing(
        &mut patched,
        GIT_HOOKS_INPUT,
        &["git-hooks.url", "git-hooks = {"],
        TREEFMT_INPUT,
        "inputs.treefmt-nix.url",
        "git-hooks input must be inserted after treefmt-nix",
    )?;
    ensure_after(
        &mut patched,
        TREEFMT_OUTPUT,
        "    flake-utils,\n",
        "outputs.flake-utils",
        "treefmt-nix must be added to outputs arguments",
    )?;
    ensure_after(
        &mut patched,
        GIT_HOOKS_OUTPUT,
        TREEFMT_OUTPUT,
        "outputs.treefmt-nix",
        "git-hooks must be added to outputs arguments",
    )?;
    // Inserting HOOK_BINDINGS wholesale when a treefmtEval binding already
    // exists would duplicate the binding and break evaluation; the lone
    // treefmtEval case was already refused above.
    if !patched
        .lines()
        .any(|line| line.trim_start().starts_with("treefmtEval ="))
    {
        let hook_bindings = HOOK_BINDINGS.replace(
            FMT_TOOLCHAIN_BINDING,
            &fmt_toolchain_binding(&patched, "package")?,
        );
        ensure_after_statement(
            &mut patched,
            &hook_bindings,
            "package = craneLib.buildPackage",
            "package binding",
            "hook bindings must be inserted after the package binding in the system let",
        )?;
    }
    ensure_after(
        &mut patched,
        FORMATTER_OUTPUT,
        "      packages.default = package;\n",
        "packages.default output",
        "formatter output must be inserted beside package outputs",
    )?;
    ensure_after(
        &mut patched,
        FORMATTING_CHECK,
        "      checks = {\n",
        "checks attrset",
        "formatting check must be inserted in checks",
    )?;
    ensure_dev_shell_packages(&mut patched, audit_tools)?;
    ensure_after(
        &mut patched,
        SHELL_HOOK,
        PRE_COMMIT_ENABLED_PACKAGES,
        "pre-commit enabledPackages",
        "dev shell must install the generated pre-commit shellHook",
    )?;

    Ok(patched)
}

/// Migrate only the statically recognized, previously generated MSRV manifest.
/// Custom/hook-only callers do not invoke this project-owned shell migration.
pub fn migrate_msrv_toolchain(content: &str) -> Result<String> {
    use rnix::ast::{Expr, InterpolPart};

    fn literal(expr: Option<Expr>) -> Option<String> {
        let Expr::Str(value) = expr.and_then(unparen)? else {
            return None;
        };
        value
            .normalized_parts()
            .into_iter()
            .try_fold(String::new(), |mut result, part| {
                match part {
                    InterpolPart::Literal(part) => result.push_str(&part),
                    InterpolPart::Interpolation(_) => return None,
                }
                Some(result)
            })
    }

    let parsed = rnix::Root::parse(content);
    if !parsed.errors().is_empty() {
        bail!("cannot parse flake.nix for the MSRV source-manifest migration");
    }
    let mut ranges = Vec::new();
    for node in parsed.syntax().descendants() {
        let Some(binding) = cast_nix_node::<rnix::ast::AttrpathValue>(node.clone()) else {
            continue;
        };
        if binding
            .attrpath()
            .is_none_or(|path| path.to_string() != "toolchainFile")
        {
            continue;
        }
        let Some(expr) = binding.value() else {
            continue;
        };
        let Some(Expr::Apply(outer)) = unparen(expr.clone()) else {
            continue;
        };
        let Some(Expr::Apply(inner)) = outer.lambda().and_then(unparen) else {
            continue;
        };
        if inner
            .lambda()
            .and_then(unparen)
            .is_none_or(|lambda| lambda.to_string() != "builtins.toFile")
            || literal(inner.argument()).as_deref() != Some("rust-toolchain-msrv.toml")
        {
            continue;
        }
        let document =
            literal(outer.argument()).and_then(|text| text.parse::<toml_edit::DocumentMut>().ok());
        let valid = document.as_ref().is_some_and(|document| {
            document.as_table().len() == 1
                && document
                    .get("toolchain")
                    .and_then(toml_edit::Item::as_table)
                    .is_some_and(|table| {
                        table.len() == 2
                            && table.get("profile").and_then(toml_edit::Item::as_str)
                                == Some("minimal")
                            && table
                                .get("channel")
                                .and_then(toml_edit::Item::as_str)
                                .is_some_and(|channel| semver::Version::parse(channel).is_ok())
                    })
        });
        if !valid {
            bail!(
                "unrecognized inline MSRV toolchain manifest; migrate toolchainFile to ./rust-toolchain-msrv.toml explicitly before regeneration"
            );
        }
        let value_node = node
            .last_child()
            .ok_or_else(|| anyhow::anyhow!("missing inline MSRV expression"))?;
        if value_node.to_string() != expr.to_string() {
            bail!("unsupported inline MSRV expression shape");
        }
        ranges.push(value_node.text_range());
    }
    if ranges.len() > 1 {
        bail!(
            "multiple inline MSRV toolchain manifests; migrate their bindings explicitly before regeneration"
        );
    }
    let mut migrated = content.to_owned();
    if let Some(range) = ranges.first() {
        migrated.replace_range(
            usize::from(range.start())..usize::from(range.end()),
            "./rust-toolchain-msrv.toml",
        );
    }
    Ok(migrated)
}

pub fn has_required_wiring(content: &str) -> bool {
    has_required_wiring_with_dev_flake(
        content,
        None,
        AuditTools {
            audit: true,
            deny: false,
            pyo3: false,
        },
    )
}

pub fn has_required_wiring_in_root(
    workspace_root: &Path,
    content: &str,
    audit_tools: AuditTools,
) -> bool {
    let dev_flake = std::fs::read_to_string(workspace_root.join("dev/flake.nix")).ok();
    has_required_wiring_with_dev_flake(content, dev_flake.as_deref(), audit_tools)
}

pub fn has_required_wiring_with_audit_tools(content: &str, audit_tools: AuditTools) -> bool {
    has_required_wiring_with_dev_flake(content, None, audit_tools)
}

fn has_input_decl(content: &str, name: &str) -> bool {
    content.contains(&format!("{name}.url"))
        || content.contains(&format!("{name} = {{"))
        || content.contains(&format!("{name}.follows"))
}

fn has_dev_partition(content: &str) -> bool {
    content.contains("partitions.dev") && content.contains("extraInputsFlake = ./dev;")
}

pub fn has_required_wiring_with_dev_flake(
    content: &str,
    dev_flake: Option<&str>,
    audit_tools: AuditTools,
) -> bool {
    let dev_partition = has_dev_partition(content);
    let has_treefmt_input = (has_input_decl(content, "treefmt-nix")
        && content.contains(TREEFMT_OUTPUT))
        || (dev_partition && dev_flake.is_some_and(|dev| has_input_decl(dev, "treefmt-nix")));
    let has_git_hooks_input = (has_input_decl(content, "git-hooks")
        && content.contains(GIT_HOOKS_OUTPUT))
        || (dev_partition && dev_flake.is_some_and(|dev| has_input_decl(dev, "git-hooks")));
    // Prefix match: new generations pass rustfmtPackage explicitly,
    // older ones call the module bare. Both shapes are wired.
    let has_treefmt_eval = content
        .contains("treefmtEval = treefmt-nix.lib.evalModule pkgs (import ./nix/treefmt.nix")
        || (dev_partition
            && content.contains(
                "treefmtEval = inputs.treefmt-nix.lib.evalModule pkgs (import ./nix/treefmt.nix",
            ));
    let has_pre_commit_check = content.contains("pre-commit-check = git-hooks.lib.${system}.run")
        || (dev_partition
            && content.contains("pre-commit-check = inputs.git-hooks.lib.${system}.run"));
    has_treefmt_input
        && has_git_hooks_input
        && has_treefmt_eval
        && has_pre_commit_check
        && [
            "hooks = import ./nix/pre-commit.nix",
            "formatter = treefmtEval.config.build.wrapper;",
            "formatting = treefmtEval.config.build.check self;",
            "pre-commit",
            "pre-commit-check.enabledPackages",
        ]
        .iter()
        .all(|snippet| content.contains(snippet))
        && has_rust_toolchain_hook_package(content)
        && has_treefmt_wrapper_argument(content)
        && has_treefmt_shell_package(content)
        && has_pre_commit_shell_hook(content)
        && (!audit_tools.audit || content.contains("cargo-audit"))
        && (!audit_tools.deny || content.contains("cargo-deny"))
}

pub fn custom_wiring_mismatches(
    content: &str,
    config: &FlakeConfig,
    require_docs_shell: bool,
) -> Vec<String> {
    custom_wiring_mismatches_with_dev_flake(content, None, config, require_docs_shell)
}

pub fn custom_wiring_mismatches_with_dev_flake(
    content: &str,
    dev_flake: Option<&str>,
    config: &FlakeConfig,
    require_docs_shell: bool,
) -> Vec<String> {
    let dev_partition = has_dev_partition(content);
    let mut missing = Vec::new();
    if !(has_input_decl(content, "treefmt-nix")
        || (dev_partition && dev_flake.is_some_and(|dev| has_input_decl(dev, "treefmt-nix"))))
    {
        missing.push("flake.nix custom mode: missing treefmt-nix input".to_owned());
    }
    if !(has_input_decl(content, "git-hooks")
        || (dev_partition && dev_flake.is_some_and(|dev| has_input_decl(dev, "git-hooks"))))
    {
        missing.push("flake.nix custom mode: missing git-hooks input".to_owned());
    }
    if !has_treefmt_eval_import(content) {
        missing.push(
            "flake.nix custom mode: missing treefmtEval import of ./nix/treefmt.nix".to_owned(),
        );
    }
    if !has_pre_commit_check_binding(content) {
        missing.push("flake.nix custom mode: missing pre-commit-check binding".to_owned());
    }
    if !content.contains("hooks = import ./nix/pre-commit.nix") {
        missing.push(
            "flake.nix custom mode: missing pre-commit hook import of ./nix/pre-commit.nix"
                .to_owned(),
        );
    }
    if !has_treefmt_wrapper_argument(content) {
        missing.push(
            "flake.nix custom mode: missing treefmtWrapper argument for pre-commit hooks"
                .to_owned(),
        );
    }
    match config.backend {
        FlakeBackend::RustCrane => {
            if !contains_binding(content, &config.toolchain_binding) {
                missing.push(format!(
                    "flake.nix custom mode: missing configured toolchain binding `{}`",
                    config.toolchain_binding
                ));
            }
            if !contains_binding(content, &config.crane_lib_binding) {
                missing.push(format!(
                    "flake.nix custom mode: missing configured crane lib binding `{}`",
                    config.crane_lib_binding
                ));
            }
            if !contains_binding(content, &config.package_binding) {
                missing.push(format!(
                    "flake.nix custom mode: missing configured package binding `{}`",
                    config.package_binding
                ));
            }
        }
        FlakeBackend::PyHarbor => {
            let namespaced = content.contains("harbor.lib.python");
            if !content.contains("py-harbor") && !content.contains("harbor-py") && !namespaced {
                missing
                    .push("flake.nix custom mode: missing py-harbor input or binding".to_owned());
            }
            if !content.contains("py-harbor.lib")
                && !content.contains("harbor-py.lib")
                && !namespaced
            {
                missing.push("flake.nix custom mode: missing py-harbor.lib usage".to_owned());
            }
        }
        FlakeBackend::Generic => {}
    }
    if config.formatter_output && !has_formatter_output(content) {
        missing.push("flake.nix custom mode: missing formatter output".to_owned());
    }
    if config.formatting_check && !has_formatting_check(content) {
        missing.push("flake.nix custom mode: missing formatting check".to_owned());
    }
    if config.pre_commit_shell_hook {
        if !has_treefmt_shell_package(content) {
            missing.push(
                "flake.nix custom mode: dev shell packages must include treefmtEval.config.build.wrapper".to_owned(),
            );
        }
        if !content.contains("pre-commit-check.enabledPackages") {
            missing.push(
                "flake.nix custom mode: dev shell missing pre-commit-check.enabledPackages"
                    .to_owned(),
            );
        }
        if !has_pre_commit_shell_hook(content) {
            missing.push(
                "flake.nix custom mode: dev shell missing pre-commit-check.shellHook".to_owned(),
            );
        }
    }
    if require_docs_shell && !has_docs_shell(content) {
        missing.push("flake.nix custom mode: missing devShells.docs".to_owned());
    }
    for package in &config.expected_outputs.packages {
        if !contains_attr_assignment(content, package) {
            missing.push(format!(
                "flake.nix custom mode: missing expected package output `{package}`"
            ));
        }
    }
    for app in &config.expected_outputs.apps {
        if !contains_attr_assignment(content, app) {
            missing.push(format!(
                "flake.nix custom mode: missing expected app output `{app}`"
            ));
        }
    }
    for shell in &config.expected_outputs.dev_shells {
        if !contains_attr_assignment(content, shell) {
            missing.push(format!(
                "flake.nix custom mode: missing expected dev shell output `{shell}`"
            ));
        }
    }
    for check in &config.expected_outputs.checks {
        if !contains_attr_assignment(content, check) {
            missing.push(format!(
                "flake.nix custom mode: missing expected check output `{check}`"
            ));
        }
    }
    for top_level in &config.expected_outputs.top_level {
        if !contains_attr_assignment(content, top_level)
            && !content.contains(&format!("{top_level}."))
        {
            missing.push(format!(
                "flake.nix custom mode: missing expected top-level output `{top_level}`"
            ));
        }
    }
    missing
}

fn contains_binding(content: &str, binding: &str) -> bool {
    if binding.contains('.') {
        content.contains(binding)
    } else {
        contains_attr_assignment(content, binding)
            || content.contains(&format!("inherit {binding}"))
            || content.contains(&format!(" {binding};"))
    }
}

fn contains_attr_assignment(content: &str, name: &str) -> bool {
    content.contains(&format!("{name} ="))
        || content.contains(&format!("{name}="))
        || content.contains(&format!("inherit {name}"))
}

fn has_docs_shell(content: &str) -> bool {
    if content.contains("docs = pkgs.mkShell")
        || content.contains("docs = py.mkUvDevShell")
        || content.contains("docs = craneLib.devShell")
    {
        return true;
    }

    let mut in_dev_shells = false;
    let mut dev_shell_depth = 0isize;

    for line in content.lines() {
        let trimmed = line.trim();

        if trimmed.starts_with("devShells.docs") {
            return true;
        }

        if !in_dev_shells {
            if trimmed.starts_with("devShells =") {
                in_dev_shells = true;
                dev_shell_depth = brace_delta(trimmed);
                if trimmed.contains("docs =") {
                    return true;
                }
                continue;
            }
            continue;
        }

        if trimmed.starts_with("docs =") {
            return true;
        }

        dev_shell_depth += brace_delta(trimmed);
        if dev_shell_depth <= 0 {
            in_dev_shells = false;
        }
    }

    false
}

fn brace_delta(line: &str) -> isize {
    line.bytes().fold(0, |depth, byte| match byte {
        b'{' => depth + 1,
        b'}' => depth - 1,
        _ => depth,
    })
}

/// Does every recognized policy import explicitly receive rustfmtPackage?
pub fn flake_passes_rustfmt_package(flake_content: &str) -> bool {
    treefmt_call_arguments(flake_content).is_ok_and(|calls| {
        calls.iter().all(|call| {
            call.as_ref()
                .is_some_and(|arguments| arguments.contains("rustfmtPackage"))
        })
    })
}

fn has_treefmt_eval_import(content: &str) -> bool {
    use rnix::ast::Expr;

    fn imports_policy(argument: Expr) -> bool {
        let Some(argument) = unparen(argument) else {
            return false;
        };
        match argument {
            Expr::Apply(call) => {
                let Some(function) = call.lambda().and_then(unparen) else {
                    return false;
                };
                if matches!(&function, Expr::Ident(id) if id.to_string() == "import") {
                    matches!(call.argument().and_then(unparen), Some(Expr::Path(path)) if path.to_string() == "./nix/treefmt.nix")
                } else {
                    // Follow an applied import, never an unused call argument.
                    imports_policy(function)
                }
            }
            Expr::LetIn(binding) => binding.body().is_some_and(imports_policy),
            Expr::With(scope) => scope.body().is_some_and(imports_policy),
            Expr::Lambda(function) => function.body().is_some_and(imports_policy),
            Expr::IfElse(branch) => {
                branch.body().is_some_and(imports_policy)
                    && branch.else_body().is_some_and(imports_policy)
            }
            Expr::BinOp(merge) if merge.operator() == Some(rnix::ast::BinOpKind::Update) => {
                merge.lhs().is_some_and(imports_policy) || merge.rhs().is_some_and(imports_policy)
            }
            _ => false,
        }
    }

    let parsed = rnix::Root::parse(content);
    if !parsed.errors().is_empty() {
        return false;
    }
    parsed.syntax().descendants().any(|node| {
        let Some(binding) = cast_nix_node::<rnix::ast::AttrpathValue>(node) else {
            return false;
        };
        if binding.attrpath().is_none_or(|path| path.to_string() != "treefmtEval") {
            return false;
        }
        let Some(Expr::Apply(module)) = binding.value().and_then(unparen) else {
            return false;
        };
        let Some(Expr::Apply(pkgs_call)) = module.lambda().and_then(unparen) else {
            return false;
        };
        let Some(Expr::Select(function)) = pkgs_call.lambda().and_then(unparen) else {
            return false;
        };
        let fn_name: String = function.to_string().split_whitespace().collect();
        if !matches!(
            fn_name.as_str(),
            "treefmt-nix.lib.evalModule" | "inputs.treefmt-nix.lib.evalModule"
        ) || !matches!(pkgs_call.argument().and_then(unparen), Some(Expr::Ident(id)) if id.to_string() == "pkgs")
        {
            return false;
        }
        module.argument().is_some_and(imports_policy)
    })
}

fn cast_nix_node<T: rnix::ast::AstNode>(node: rnix::SyntaxNode) -> Option<T> {
    T::cast(node)
}

fn unparen(mut expr: rnix::ast::Expr) -> Option<rnix::ast::Expr> {
    while let rnix::ast::Expr::Paren(paren) = expr {
        expr = paren.expr()?;
    }
    Some(expr)
}

/// None denotes an unapplied module (arguments supplied by evalModule).
/// Dynamic call arguments need evaluated evidence, never guessed attributes.
fn treefmt_call_arguments(content: &str) -> Result<Vec<Option<BTreeSet<String>>>, String> {
    use rnix::ast::{Attr, Entry, Expr, HasEntry};

    let parsed = rnix::Root::parse(content);
    // Also accept a binding fragment, as used by the wiring migration tests.
    let parsed = if parsed.errors().is_empty() {
        parsed
    } else {
        rnix::Root::parse(&format!("{{ {content} }}"))
    };
    if !parsed.errors().is_empty() {
        return Err("cannot parse treefmt call-site".to_owned());
    }
    let mut calls = Vec::new();
    for node in parsed.syntax().descendants() {
        let Some(import) = cast_nix_node::<rnix::ast::Apply>(node.clone()) else {
            continue;
        };
        if !matches!(import.lambda().and_then(unparen), Some(Expr::Ident(id)) if id.to_string() == "import")
            || !matches!(import.argument().and_then(unparen), Some(Expr::Path(path)) if path.to_string() == "./nix/treefmt.nix")
        {
            continue;
        }
        let mut call_node = node;
        while let Some(parent) = call_node.parent() {
            if parent.kind() != rnix::SyntaxKind::NODE_PAREN {
                break;
            }
            call_node = parent;
        }
        let application = call_node.parent().filter(|parent| {
            parent.kind() == rnix::SyntaxKind::NODE_APPLY
                && parent.first_child().as_ref() == Some(&call_node)
        });
        let Some(application) = application.and_then(cast_nix_node::<rnix::ast::Apply>) else {
            calls.push(None);
            continue;
        };
        let Some(Expr::AttrSet(arguments)) = application.argument().and_then(unparen) else {
            return Err(
                "treefmt import uses dynamic arguments; evaluated evidence is required".to_owned(),
            );
        };
        let mut names = BTreeSet::new();
        for entry in arguments.entries() {
            let attrs = match entry {
                Entry::Inherit(inherit) => inherit.attrs().collect::<Vec<_>>(),
                Entry::AttrpathValue(value) => value
                    .attrpath()
                    .and_then(|path| path.attrs().next())
                    .into_iter()
                    .collect(),
            };
            for attr in attrs {
                let Attr::Ident(ident) = attr else {
                    return Err("treefmt import uses non-identifier argument names; evaluated evidence is required".to_owned());
                };
                names.insert(ident.to_string());
            }
        }
        calls.push(Some(names));
    }
    if calls.is_empty() {
        return Err(
            "no supported import of ./nix/treefmt.nix found; evaluated evidence is required"
                .to_owned(),
        );
    }
    Ok(calls)
}

fn treefmt_module_pattern(module_content: &str) -> Option<rnix::ast::Pattern> {
    let parsed = rnix::Root::parse(module_content);
    if !parsed.errors().is_empty() {
        return None;
    }
    let mut expr = parsed.tree().expr()?;
    while let rnix::ast::Expr::Paren(paren) = expr {
        expr = paren.expr()?;
    }
    let rnix::ast::Expr::Lambda(lambda) = expr else {
        return None;
    };
    match lambda.param()? {
        rnix::ast::Param::Pattern(pattern) => Some(pattern),
        rnix::ast::Param::IdentParam(_) => None,
    }
}

/// Does a nix/treefmt.nix module require the rustfmtPackage parameter?
pub fn treefmt_module_wants_rustfmt_package(module_content: &str) -> bool {
    treefmt_module_pattern(module_content).is_some_and(|pattern| {
        pattern.pat_entries().any(|entry| {
            entry
                .ident()
                .is_some_and(|ident| ident.to_string() == "rustfmtPackage")
                && entry.question_token().is_none()
        })
    })
}

/// Check the statically recognized import's argument contract. This is not
/// proof that the module body evaluates. Ellipsis permits extra arguments,
/// but never supplies missing required arguments.
pub fn treefmt_call_module_mismatch(flake_content: &str, module_content: &str) -> Option<String> {
    let calls = match treefmt_call_arguments(flake_content) {
        Ok(calls) => calls,
        Err(message) => return Some(message),
    };
    let Some(pattern) = treefmt_module_pattern(module_content) else {
        return Some(
            "unsupported treefmt module signature; evaluated evidence is required".to_owned(),
        );
    };
    let declared: BTreeSet<String> = pattern
        .pat_entries()
        .filter_map(|entry| entry.ident().map(|ident| ident.to_string()))
        .collect();
    for arguments in calls {
        if let Some(arguments) = arguments {
            for entry in pattern.pat_entries() {
                let name = entry.ident()?.to_string();
                if entry.question_token().is_none() && !arguments.contains(&name) {
                    return Some(format!(
                        "nix/treefmt.nix requires {name} but flake.nix does not pass it to the import; regenerate the call/module pair with `simit init flake`"
                    ));
                }
            }
            if let (None, Some(extra)) = (
                pattern.ellipsis_token(),
                arguments.difference(&declared).next(),
            ) {
                return Some(format!(
                    "flake.nix passes {extra} but nix/treefmt.nix cannot accept it (no `...` in its parameters)"
                ));
            }
        } else {
            // These are supplied by evalModule. Additional required arguments
            // may come from custom _module.args, which needs evaluated evidence.
            let module_args = ["pkgs", "lib", "config", "options", "specialArgs"];
            for entry in pattern.pat_entries() {
                let name = entry.ident()?.to_string();
                if entry.question_token().is_none() && !module_args.contains(&name.as_str()) {
                    return Some(format!(
                        "nix/treefmt.nix requires {name} but flake.nix does not pass it; regenerate the call/module pair with `simit init flake` or provide evaluated custom module-argument evidence"
                    ));
                }
            }
        }
    }
    None
}

/// Recognize the producer's exact policy contract, allowing formatting and
/// comments but no extra definitions that could disable required formatters.
/// Custom/imported policies require evaluated evidence; substring discovery
/// is never sufficient authority to remove their standalone hooks.
pub fn is_generated_treefmt(content: &str, languages: &Languages, rust_edition: &str) -> bool {
    fn tokens(source: &str) -> Option<Vec<(rnix::SyntaxKind, String)>> {
        let parsed = rnix::Root::parse(source);
        if !parsed.errors().is_empty() {
            return None;
        }
        Some(
            parsed
                .syntax()
                .descendants_with_tokens()
                .filter_map(|node| {
                    let token = node.into_token()?;
                    (!matches!(
                        token.kind(),
                        rnix::SyntaxKind::TOKEN_WHITESPACE | rnix::SyntaxKind::TOKEN_COMMENT
                    ))
                    .then(|| (token.kind(), token.text().to_owned()))
                })
                .collect(),
        )
    }
    match (
        tokens(content),
        tokens(&treefmt_nix(*languages, rust_edition)),
    ) {
        (Some(actual), Some(expected)) => actual == expected,
        _ => false,
    }
}

mod treefmt_hook;

pub fn has_required_pre_commit(
    content: &str,
    languages: &Languages,
    rust_version: Option<&str>,
    audit_tools: AuditTools,
) -> bool {
    has_required_pre_commit_with_components(content, languages, rust_version, audit_tools, &[])
}

pub fn has_required_pre_commit_with_components(
    content: &str,
    languages: &Languages,
    rust_version: Option<&str>,
    audit_tools: AuditTools,
    components: &[FlakeComponent],
) -> bool {
    let selected = |component: FlakeComponent, detected: bool| {
        if components.is_empty() {
            detected
        } else {
            components.contains(&component)
        }
    };
    let treefmt_selected = selected(FlakeComponent::Treefmt, true);

    (!treefmt_selected || treefmt_hook::matches(content))
        && (!selected(FlakeComponent::CargoFmt, languages.rust)
            || treefmt_selected
            || (content.contains("cargo-fmt") && content.contains("cargo fmt --all -- --check")))
        && (!selected(FlakeComponent::CargoClippy, languages.rust)
            || (content.contains("cargo-clippy")
                && content.contains("cargo clippy")
                && content.contains("--all-targets")
                && content.contains("--all-features")
                && content.contains("--deny warnings")))
        && (!selected(FlakeComponent::CargoAudit, languages.rust)
            || (content.contains("cargo-audit") && content.contains("cargo audit")))
        && (!selected(
            FlakeComponent::CargoDeny,
            languages.rust && audit_tools.deny,
        ) || (content.contains("cargo-deny")
            && content.contains("cargo deny check bans licenses sources")
            && content.contains("pkgs.cargo-deny")))
        && (!selected(FlakeComponent::NixFlakeCheck, languages.nix)
            || (content.contains("nix-flake-check") && content.contains("flake check")))
        && (!selected(FlakeComponent::UvRuffFormat, languages.uv_python)
            || treefmt_selected
            || (content.contains("uv-ruff-format")
                && content.contains("uv run ruff format --check .")))
        && (!selected(FlakeComponent::UvMypy, languages.uv_python)
            || (content.contains("uv-mypy") && content.contains("uv run mypy .")))
        && (!(selected(
            FlakeComponent::CargoMsrv,
            languages.rust && rust_version.is_some(),
        ) && rust_version.is_some())
            || rust_version.is_some_and(|version| {
                let toolchain_version = rust_overlay_version(version);
                content.contains("cargo-msrv")
                    && content.contains("cargo check MSRV")
                    && content.contains(&format!(
                        "pkgs.rust-bin.stable.\"{toolchain_version}\".default"
                    ))
                    && content.contains("cargo check --workspace --all-features")
                    && content.contains("\"pre-push\"")
                    && content.contains("\"manual\"")
            }))
}

pub fn patch_error(anchor: &str, reason: &str) -> anyhow::Error {
    anyhow::anyhow!(
        "cannot patch flake.nix: missing or ambiguous anchor `{anchor}`; {reason}; run `simit init flake --print` to get the generated template and apply the wiring manually"
    )
}

fn ensure_after(
    content: &mut String,
    snippet: &str,
    anchor: &str,
    anchor_name: &str,
    reason: &str,
) -> Result<()> {
    if content.contains(snippet.trim_end()) {
        return Ok(());
    }

    let index = unique_anchor(content, anchor, anchor_name, reason)? + anchor.len();
    content.insert_str(index, snippet);
    Ok(())
}

fn ensure_after_any_missing(
    content: &mut String,
    snippet: &str,
    existing_snippets: &[&str],
    anchor: &str,
    anchor_name: &str,
    reason: &str,
) -> Result<()> {
    if existing_snippets
        .iter()
        .any(|existing| content.contains(existing))
    {
        return Ok(());
    }
    ensure_after(content, snippet, anchor, anchor_name, reason)
}

fn ensure_after_statement(
    content: &mut String,
    snippet: &str,
    anchor: &str,
    anchor_name: &str,
    reason: &str,
) -> Result<()> {
    if content.contains(snippet.trim_end()) {
        return Ok(());
    }

    let start = unique_anchor(content, anchor, anchor_name, reason)?;
    let Some(offset) = content[start..].find(";\n") else {
        bail!(patch_error(anchor_name, reason));
    };
    content.insert_str(start + offset + 2, snippet);
    Ok(())
}

fn ensure_dev_shell_packages(content: &mut String, audit_tools: AuditTools) -> Result<()> {
    if !has_treefmt_shell_package(content) {
        let index = unique_anchor(
            content,
            "        packages = with pkgs; [\n",
            "devShell packages",
            "add treefmtEval.config.build.wrapper to the dev shell packages",
        )?;
        content.insert_str(
            index + "        packages = with pkgs; [\n".len(),
            TREEFMT_SHELL_PACKAGE,
        );
    }
    if audit_tools.audit {
        ensure_explicit_dev_shell_package(
            content,
            CARGO_AUDIT_PACKAGE,
            "devShell cargo audit package",
            "cargo-audit must be available in simit-managed Rust dev shells",
        )?;
    }
    if audit_tools.deny {
        ensure_explicit_dev_shell_package(
            content,
            CARGO_DENY_PACKAGE,
            "devShell cargo deny package",
            "cargo-deny must be available when dependency policy checks are enabled",
        )?;
    }

    if !content.contains(PRE_COMMIT_PACKAGE) {
        ensure_after(
            content,
            PRE_COMMIT_PACKAGE,
            "          cargo-nextest\n",
            "devShell cargo-nextest package",
            "pre-commit package must be inserted into devShell packages",
        )?;
    }

    if content.contains(PRE_COMMIT_ENABLED_PACKAGES.trim_end()) {
        return Ok(());
    }

    ensure_replace(
        content,
        "        ];\n",
        PRE_COMMIT_ENABLED_PACKAGES,
        "devShell packages closing bracket",
        "pre-commit enabled packages must be appended to devShell packages",
    )
}

fn ensure_explicit_dev_shell_package(
    content: &mut String,
    package: &str,
    anchor_name: &str,
    reason: &str,
) -> Result<()> {
    if content.contains(package.trim_end()) {
        return Ok(());
    }

    ensure_after(
        content,
        package,
        "        packages = with pkgs; [\n",
        anchor_name,
        reason,
    )
}

fn ensure_replace(
    content: &mut String,
    old: &str,
    new: &str,
    anchor_name: &str,
    reason: &str,
) -> Result<()> {
    let index = unique_anchor(content, old, anchor_name, reason)?;
    content.replace_range(index..index + old.len(), new);
    Ok(())
}

fn unique_anchor(content: &str, anchor: &str, anchor_name: &str, reason: &str) -> Result<usize> {
    let mut matches = content.match_indices(anchor);
    let Some((index, _)) = matches.next() else {
        bail!(patch_error(anchor_name, reason));
    };
    if matches.next().is_some() {
        bail!(patch_error(anchor_name, reason));
    }
    Ok(index)
}

/// Dev-shell package list shared by [`template`] and [`cross_template`].
/// Inserted via marker replacement after rendering so both outputs stay
/// byte-identical to the previous inline lists.
const DEVSHELL_PACKAGES_MARKER: &str = "@@DEVSHELL_PACKAGES@@";
const DEVSHELL_PACKAGES: &str = "        packages = with pkgs; [\n          treefmtEval.config.build.wrapper\n          cargo-about\n          cargo-audit\n          cargo-cyclonedx\n          cargo-deny\n          cargo-llvm-cov\n          cargo-sbom\n          cargo-nextest\n          cosign\n          file\n          gnutar\n          gzip\n          jq\n          minisign\n          nodejs\n          pre-commit\n          rpm\n          util-linux\n          unzip\n          zip\n          reprepro\n          rust-analyzer\n          taplo\n        ] ++ pre-commit-check.enabledPackages;";

fn msrv_shell(rust_version: Option<&str>, attribute: &str) -> String {
    if rust_version.is_none() {
        return String::new();
    }
    format!(
        r#"{attribute} = let
        msrvToolchain = harbor.lib.rust.mkToolchain {{
          inherit pkgs;
          toolchainFile = ./rust-toolchain-msrv.toml;
          withRustAnalyzer = false;
          crossTargets = [];
        }};
      in (harbor.lib.rust.mkDevShells {{
        inherit pkgs;
        inherit (msrvToolchain) craneLib;
        cross = harbor.lib.rust.mkCross {{inherit pkgs system; enableOsxcross = false;}};
        opencodeLsp.enable = false;
        extraEnv = {{RUSTFLAGS = ""; CARGO_ENCODED_RUSTFLAGS = "";}};
      }}).default;"#
    )
}

fn template(
    audit_tools: AuditTools,
    rust_version: Option<&str>,
    contract: HarborContractVersion,
) -> String {
    let harbor_url = contract.input_url();
    let inputs_block = match contract {
        HarborContractVersion::V1Inline => format!(
            r#"  inputs = {{
    harbor.url = "{harbor_url}";
    nixpkgs.follows = "harbor/nixpkgs";
    rust-overlay.follows = "harbor/rust-overlay";
    crane.follows = "harbor/crane";
    flake-utils.url = "github:numtide/flake-utils";
    treefmt-nix.url = "github:numtide/treefmt-nix";
    git-hooks.url = "github:cachix/git-hooks.nix";
  }};"#
        ),
        HarborContractVersion::V2Gitlink => format!(
            r#"  inputs = {{
    harbor.url = "{harbor_url}";
    nixpkgs.follows = "harbor/nixpkgs";
    rust-overlay.follows = "harbor/rust-overlay";
    crane.follows = "harbor/crane";
    flake-utils.follows = "harbor/flake-utils";
    treefmt-nix.follows = "harbor/treefmt-nix";
    git-hooks.follows = "harbor/git-hooks";
  }};"#
        ),
    };
    let mut content = r#"{
  description = "Rust project";

@@INPUTS_BLOCK@@

  outputs = {
    self,
    harbor,
    nixpkgs,
    rust-overlay,
    crane,
    flake-utils,
    treefmt-nix,
    git-hooks,
    ...
  }:
    flake-utils.lib.eachDefaultSystem (system: let
      pkgs = import nixpkgs {
        inherit system;
        overlays = [(import rust-overlay)];
      };

      toolchain = harbor.lib.rust.mkToolchain {inherit pkgs;};
      inherit (toolchain) craneLib rustToolchain;
      fmtToolchain = harbor.lib.rust.mkToolchain {inherit pkgs; toolchainProfile = "nightly";};
      src = craneLib.cleanCargoSource ./.;
      commonArgs = {
        inherit src;
        strictDeps = true;
      };
      cargoArtifacts = craneLib.buildDepsOnly commonArgs;
      package = craneLib.buildPackage (commonArgs // {inherit cargoArtifacts;});
      treefmtEval = treefmt-nix.lib.evalModule pkgs (import ./nix/treefmt.nix { rustfmtPackage = fmtToolchain.rustToolchain; });
      pre-commit-check = git-hooks.lib.${system}.run {
        src = ./.;
        hooks = import ./nix/pre-commit.nix {
          inherit pkgs;
          treefmtWrapper = treefmtEval.config.build.wrapper;
          inherit rustToolchain;
        };
      };
    in {
      packages.default = package;
      formatter = treefmtEval.config.build.wrapper;
      checks = {
        default = package;
        formatting = treefmtEval.config.build.check self;
        clippy = craneLib.cargoClippy (commonArgs
          // {
            inherit cargoArtifacts;
            cargoClippyExtraArgs = "--all-targets --all-features -- --deny warnings";
          });
        fmt = craneLib.cargoFmt {inherit src;};
      };
      devShells.default = craneLib.devShell {
        checks = self.checks.${system};
        @@DEVSHELL_PACKAGES@@
        shellHook = pre-commit-check.shellHook;
      };
      @@MSRV_SHELL@@
      apps.local-check-fast = {
        type = "app";
        program = let
          script = pkgs.writeShellApplication {
            name = "local-check-fast";
            runtimeInputs = with pkgs; [
              cargo-deny
              git
              jq
              rustToolchain
            ];
            text = ''
              set -euo pipefail
              cargo test --workspace --all-features
              cargo clippy --workspace --all-targets --all-features -- --deny warnings
              cargo deny check bans licenses sources
              cargo package --workspace --allow-dirty --list >/dev/null
            '';
          };
        in "${script}/bin/local-check-fast";
        meta.description = "Run fast local validation checks";
      };
      apps.local-check-release = {
        type = "app";
        program = let
          script = pkgs.writeShellApplication {
            name = "local-check-release";
            runtimeInputs = with pkgs; [
              cargo-about
              cargo-cyclonedx
              cargo-deny
              cargo-sbom
              cosign
              jq
              minisign
              rustToolchain
            ];
            text = ''
              set -euo pipefail
              version="''${1:-}"
              if [ -z "$version" ]; then
                echo "usage: local-check-release <version>" >&2
                exit 2
              fi
              repo="$(git rev-parse --show-toplevel 2>/dev/null || pwd)"
              cd "$repo"
              ${self.apps.${system}.local-check-fast.program}
              manifest="release/artifacts.json"
              mkdir -p release
              jq -n --arg version "$version" \
                '{version: $version, artifacts: [], skipped: [], generated_by: "simit local-check-release"}' \
                > "$manifest.tmp"
              mv "$manifest.tmp" "$manifest"
              manifest_add_file() {
                path="$1"
                producer="$2"
                [ -f "$path" ] || return 0
                sha256="$(sha256sum "$path" | awk '{print $1}')"
                jq --arg path "$path" --arg sha256 "$sha256" --arg producer "$producer" \
                  '.artifacts += [{path: $path, sha256: $sha256, producer: $producer}]' \
                  "$manifest" > "$manifest.tmp"
                mv "$manifest.tmp" "$manifest"
              }
              manifest_skip() {
                name="$1"
                reason="$2"
                jq --arg name "$name" --arg reason "$reason" \
                  '.skipped += [{name: $name, reason: $reason}]' \
                  "$manifest" > "$manifest.tmp"
                mv "$manifest.tmp" "$manifest"
              }
              if [ -f about-template.hbs ]; then
                cargo about generate --output-file release/THIRD_PARTY_LICENSES.html about-template.hbs
                manifest_add_file release/THIRD_PARTY_LICENSES.html cargo-about
              else
                echo "warning: about-template.hbs not found; skipping cargo-about report" >&2
                manifest_skip cargo-about "about-template.hbs not found"
              fi
              cargo sbom --output-format cyclone_dx_json_1_5 > "release/''${version}.cdx.json"
              cargo sbom --output-format spdx_json_2_3 > "release/''${version}.spdx.json"
              manifest_add_file "release/''${version}.cdx.json" cargo-sbom-cyclonedx
              manifest_add_file "release/''${version}.spdx.json" cargo-sbom-spdx
              if [ -n "''${COSIGN_PRIVATE_KEY:-}" ]; then
                echo "COSIGN_PRIVATE_KEY present; local release parity will not sign or upload" >&2
              else
                echo "warning: keyless Sigstore and COSIGN_PRIVATE_KEY unavailable locally; skipping local cosign signing" >&2
                manifest_skip cosign "keyless Sigstore and COSIGN_PRIVATE_KEY unavailable locally"
              fi
              if [ -x scripts/release-local-check.sh ]; then
                bash scripts/release-local-check.sh "$version"
              fi
              echo "local release parity dry-run passed for ''${version}; no external publish was attempted"
            '';
          };
        in "${script}/bin/local-check-release";
        meta.description = "Run local release parity checks without publishing";
      };
      apps.local-release-deploy = {
        type = "app";
        program = let
          script = pkgs.writeShellApplication {
            name = "local-release-deploy";
            runtimeInputs = with pkgs; [
              git
              jq
            ];
            text = ''
              set -euo pipefail
              version="''${1:-}"
              publish_flag="''${2:-}"
              publish_version="''${3:-}"
              if [ -z "$version" ] || [ "$publish_flag" != "--publish" ] || [ "$publish_version" != "$version" ]; then
                echo "usage: local-release-deploy <version> --publish <version>" >&2
                echo "refusing to publish without an explicit matching confirmation" >&2
                exit 2
              fi
              repo="$(git rev-parse --show-toplevel 2>/dev/null || pwd)"
              cd "$repo"
              ${self.apps.${system}.local-check-release.program} "$version"
              if ! jq -e --arg version "$version" '.version == $version' release/artifacts.json >/dev/null; then
                echo "release/artifacts.json is missing or does not match version $version" >&2
                exit 1
              fi
              if [ -x scripts/local-release-deploy.sh ]; then
                SIMIT_LOCAL_RELEASE_CHECK_DONE=1 exec bash scripts/local-release-deploy.sh "$version" --publish "$version"
              fi
              echo "local-release-deploy has no project publisher hook at scripts/local-release-deploy.sh" >&2
              echo "Homebrew-capable hooks must build Darwin tarballs and gate tap pushes on HOMEBREW_TAP_TOKEN" >&2
              echo "local-check-release must remain non-publishing: no brew bump, git push, upload, or cargo publish" >&2
              exit 2
            '';
          };
        in "${script}/bin/local-release-deploy";
        meta.description = "Run the guarded local release deployment hook";
      };
    });
}

"#
    .to_owned();
    content = content.replace("@@INPUTS_BLOCK@@", &inputs_block);
    content = content.replace(DEVSHELL_PACKAGES_MARKER, DEVSHELL_PACKAGES);
    content = content.replace(
        "@@MSRV_SHELL@@",
        &msrv_shell(rust_version, "devShells.msrv"),
    );
    insert_template_audit_packages(&mut content, audit_tools);
    content
}

fn python_template(project: &python::Project, contract: HarborContractVersion) -> String {
    let package_name = format!("{}-cpu", project.name);
    let env_name = format!("{}-cpu-env", project.name);
    let scripts = if project.scripts.is_empty() {
        format!("            \"{}\"\n", project.name)
    } else {
        project
            .scripts
            .iter()
            .fold(String::new(), |mut output, script| {
                writeln!(output, "            \"{script}\"").expect("write");
                output
            })
    };
    let dev_group = if project.dependency_groups.iter().any(|group| group == "dev") {
        "dev"
    } else {
        "default"
    };
    let cpu_extra = if project.optional_extras.iter().any(|extra| extra == "cpu") {
        "cpu"
    } else {
        "default"
    };
    let python_comment = project
        .requires_python
        .as_deref()
        .map(|requires| format!("  # Python requirement from pyproject.toml: {requires}\n"))
        .unwrap_or_default();
    let first_script = project
        .scripts
        .first()
        .map_or(project.name.as_str(), String::as_str);

    let harbor_url = contract.input_url();
    let inputs_block = match contract {
        HarborContractVersion::V1Inline => format!(
            r#"  inputs = {{
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

    harbor = {{
      url = "{harbor_url}";
      inputs.nixpkgs.follows = "nixpkgs";
    }};

    treefmt-nix.url = "github:numtide/treefmt-nix";
    git-hooks.url = "github:cachix/git-hooks.nix";
  }};"#
        ),
        HarborContractVersion::V2Gitlink => format!(
            r#"  inputs = {{
    harbor.url = "{harbor_url}";
    nixpkgs.follows = "harbor/nixpkgs";
    nixpkgs-darwin.follows = "harbor/nixpkgs-darwin";
    treefmt-nix.follows = "harbor/treefmt-nix";
    git-hooks.follows = "harbor/git-hooks";
  }};"#
        ),
    };

    format!(
        r#"{{
  description = "{name}: Python uv project";
{python_comment}
{inputs_block}

  outputs = {{
    self,
    nixpkgs,
    harbor,
    treefmt-nix,
    git-hooks,
    ...
  }}:
    let
      py = harbor.lib.python;

      mkDevShells =
        system:
        let
          pkgs = py.mkPkgs {{ inherit system; }};
          treefmtEval = treefmt-nix.lib.evalModule pkgs (import ./nix/treefmt.nix);
          pre-commit-check = git-hooks.lib.${{system}}.run {{
            src = ./.;
            hooks = import ./nix/pre-commit.nix {{
              inherit pkgs;
              treefmtWrapper = treefmtEval.config.build.wrapper;
            }};
          }};
        in
        {{
          default = py.mkUvDevShell {{
            inherit pkgs;
            uvExtra = "{cpu_extra}";
            devGroup = "{dev_group}";
            extraPackages = [treefmtEval.config.build.wrapper] ++ pre-commit-check.enabledPackages;
            shellHookSuffix = pre-commit-check.shellHook;
          }};
        }};

      mkPythonPackage =
        system:
        let
          pkgs = py.mkPkgs {{ inherit system; }};
          python = pkgs.python313;
        in
        py.mkUvAppPackage {{
          inherit pkgs python;
          name = "{package_name}";
          envName = "{env_name}";
          workspaceRoot = ./.;
          dependencies = {{
            {name} = [ "{cpu_extra}" ];
          }};
          scripts = [
{scripts}          ];
        }};

      mkPythonCheckEnv =
        system:
        let
          pkgs = py.mkPkgs {{ inherit system; }};
          python = pkgs.python313;
        in
        py.mkUvCheckEnv {{
          inherit pkgs python;
          name = "{env_name}-check";
          workspaceRoot = ./.;
          dependencies = {{
            {name} = [
              "{cpu_extra}"
              "{dev_group}"
            ];
          }};
        }};

      mkChecks =
        system:
        let
          pkgs = py.mkPkgs {{ inherit system; }};
          treefmtEval = treefmt-nix.lib.evalModule pkgs (import ./nix/treefmt.nix);
          checkEnv = mkPythonCheckEnv system;
          package = self.packages.${{system}}.{package_name};
        in
        {{
          flake-eval = pkgs.runCommand "{name}-flake-eval" {{ }} ''
            test -x ${{package}}/bin/{first_script}
            mkdir -p $out
            echo ok > $out/result
          '';
          formatting = treefmtEval.config.build.check self;
          offline-tests = pkgs.runCommand "{name}-offline-tests" {{ }} ''
            export HOME=$TMPDIR/home
            export XDG_CACHE_HOME=$TMPDIR/cache
            mkdir -p "$HOME" "$XDG_CACHE_HOME" "$out"
            cd ${{./.}}
            ${{checkEnv}}/bin/python -m pytest -p no:cacheprovider
            echo ok > $out/result
          '';
          typecheck = pkgs.runCommand "{name}-typecheck" {{ }} ''
            export HOME=$TMPDIR/home
            export XDG_CACHE_HOME=$TMPDIR/cache
            mkdir -p "$HOME" "$XDG_CACHE_HOME" "$out"
            cd ${{./.}}
            ${{checkEnv}}/bin/python -m mypy .
            echo ok > $out/result
          '';
        }};

    in
    {{
      devShells = py.forAllSystems mkDevShells;

      packages = py.forPackageSystems (
        system:
        let
          package = mkPythonPackage system;
        in
        {{
          {package_name} = package;
          default = package;
        }}
      );

      apps = py.forPackageSystems (
        system:
        let
          package = self.packages.${{system}}.{package_name};
        in
        {{
          {package_name} = {{
            type = "app";
            program = "${{package}}/bin/{first_script}";
          }};
          default = self.apps.${{system}}.{package_name};
        }}
      );

      formatter = py.forAllSystems (
        system:
        let
          pkgs = py.mkPkgs {{ inherit system; }};
          treefmtEval = treefmt-nix.lib.evalModule pkgs (import ./nix/treefmt.nix);
        in
        treefmtEval.config.build.wrapper
      );

      checks = py.forPackageSystems mkChecks;
    }};
}}
"#,
        name = project.name,
        python_comment = python_comment,
        cpu_extra = cpu_extra,
        dev_group = dev_group,
        package_name = package_name,
        env_name = env_name,
        scripts = scripts,
        first_script = first_script,
        inputs_block = inputs_block,
    )
}

/// Render the `targets = [ "native" ... ];` body shared by the mkCrossPackages
/// call. Targets keep canonical ordering regardless of CLI order.
fn cross_target_list(targets: &[FlakeTargetArg]) -> String {
    let mut ordered: Vec<FlakeTargetArg> = FlakeTargetArg::all()
        .into_iter()
        .filter(|target| targets.contains(target))
        .collect();
    if ordered.is_empty() {
        ordered.push(FlakeTargetArg::Native);
    }
    ordered
        .iter()
        .map(|target| format!("\"{}\"", target.key()))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Nix expression for `packages.default`. Prefer the native attr; otherwise
/// fall back to the first requested target's output attr.
fn cross_default_attr(targets: &[FlakeTargetArg]) -> String {
    let ordered: Vec<FlakeTargetArg> = FlakeTargetArg::all()
        .into_iter()
        .filter(|target| targets.contains(target))
        .collect();
    // The native target's output attr is bare "${pname}"; everything else is
    // suffixed. Default to native when present or when no targets are selected.
    match ordered
        .iter()
        .copied()
        .find(|target| *target != FlakeTargetArg::Native)
    {
        Some(first_non_native) if !ordered.contains(&FlakeTargetArg::Native) => {
            format!("crossPackages.\"${{pname}}-{}\"", first_non_native.key())
        }
        _ => "crossPackages.${pname}".to_owned(),
    }
}

/// Render an rs-harbor-based multi-target flake that builds the requested cross
/// targets through `rs-harbor.lib.mkCrossPackages`.
pub fn cross_template(targets: &[FlakeTargetArg], audit_tools: AuditTools) -> String {
    cross_template_for_contract(targets, audit_tools, HarborContractVersion::V1Inline)
}

pub fn cross_template_for_contract(
    targets: &[FlakeTargetArg],
    audit_tools: AuditTools,
    contract: HarborContractVersion,
) -> String {
    cross_template_with_msrv(targets, audit_tools, None, contract)
}

fn cross_template_with_msrv(
    targets: &[FlakeTargetArg],
    audit_tools: AuditTools,
    rust_version: Option<&str>,
    contract: HarborContractVersion,
) -> String {
    let target_list = cross_target_list(targets);
    let default_attr = cross_default_attr(targets);
    let harbor_url = contract.input_url();
    let inputs_block = match contract {
        HarborContractVersion::V1Inline => format!(
            r#"  inputs = {{
    harbor.url = "{harbor_url}";

    nixpkgs.follows = "harbor/nixpkgs";
    rust-overlay.follows = "harbor/rust-overlay";
    crane.follows = "harbor/crane";
    flake-utils.url = "github:numtide/flake-utils";

    treefmt-nix = {{
      url = "github:numtide/treefmt-nix";
      inputs.nixpkgs.follows = "nixpkgs";
    }};
    git-hooks = {{
      url = "github:cachix/git-hooks.nix";
      inputs.nixpkgs.follows = "nixpkgs";
    }};
  }};"#
        ),
        HarborContractVersion::V2Gitlink => format!(
            r#"  inputs = {{
    harbor.url = "{harbor_url}";

    nixpkgs.follows = "harbor/nixpkgs";
    rust-overlay.follows = "harbor/rust-overlay";
    crane.follows = "harbor/crane";
    flake-utils.follows = "harbor/flake-utils";
    treefmt-nix.follows = "harbor/treefmt-nix";
    git-hooks.follows = "harbor/git-hooks";
  }};"#
        ),
    };
    let mut content = format!(
        r#"{{
  description = "Rust project";

  # Advertise the canix Attic cache so cross builds substitute prebuilt
  # toolchains and cross artifacts instead of rebuilding them locally.
  nixConfig = {{
    extra-substituters = ["{CANIX_CACHE_URL}"];
    extra-trusted-public-keys = [
      "{CANIX_CACHE_KEY}"
      "{NIXOS_CACHE_KEY}"
    ];
  }};

{inputs_block}

  outputs = {{
    self,
    nixpkgs,
    harbor,
    rust-overlay,
    crane,
    flake-utils,
    treefmt-nix,
    git-hooks,
    ...
  }}:
    flake-utils.lib.eachDefaultSystem (system: let
      pkgs = import nixpkgs {{
        inherit system;
        overlays = [(import rust-overlay)];
      }};

      toolchain = harbor.lib.rust.mkToolchain {{inherit pkgs;}};
      inherit (toolchain) craneLib buildCache;
      rustToolchain = toolchain.rustToolchain;
      fmtToolchain = harbor.lib.rust.mkToolchain {{inherit pkgs; toolchainProfile = "nightly";}};
      cross = harbor.lib.rust.mkCross {{inherit pkgs system;}};

      cargoToml = builtins.fromTOML (builtins.readFile ./Cargo.toml);
      pname = cargoToml.package.name or cargoToml.workspace.package.name;

      src = craneLib.cleanCargoSource ./.;
      commonArgs = {{
        inherit src;
        strictDeps = true;
      }};

      crossPackages = harbor.lib.rust.mkCrossPackages {{
        inherit pkgs cross pname commonArgs;
        inherit (toolchain) craneLib;
        inherit buildCache;
        targets = [{target_list}];
      }};

      treefmtEval = treefmt-nix.lib.evalModule pkgs (import ./nix/treefmt.nix {{ rustfmtPackage = fmtToolchain.rustToolchain; }});
      pre-commit-check = git-hooks.lib.${{system}}.run {{
        src = ./.;
        hooks = import ./nix/pre-commit.nix {{
          inherit pkgs;
          treefmtWrapper = treefmtEval.config.build.wrapper;
          inherit rustToolchain;
        }};
      }};
    in {{
      packages =
        crossPackages
        // {{
          default = {default_attr};
        }};
      formatter = treefmtEval.config.build.wrapper;
      checks = {{
        default = {default_attr};
        formatting = treefmtEval.config.build.check self;
        clippy = craneLib.cargoClippy (commonArgs
          // {{
            cargoArtifacts = craneLib.buildDepsOnly commonArgs;
            cargoClippyExtraArgs = "--all-targets --all-features -- --deny warnings";
          }});
        fmt = craneLib.cargoFmt {{inherit src;}};
      }};
      devShells = (harbor.lib.rust.mkDevShells {{
        inherit pkgs cross;
        inherit (toolchain) craneLib;
        @@DEVSHELL_PACKAGES@@
        extraShellHook = pre-commit-check.shellHook;
      }}) // {{
        @@MSRV_SHELL@@
      }};
      apps.local-check-fast = {{
        type = "app";
        program = let
          script = pkgs.writeShellApplication {{
            name = "local-check-fast";
            runtimeInputs = with pkgs; [
              cargo-deny
              git
              jq
              rustToolchain
            ];
            text = ''
              set -euo pipefail
              cargo test --workspace --all-features
              cargo clippy --workspace --all-targets --all-features -- --deny warnings
              cargo deny check bans licenses sources
              cargo package --workspace --allow-dirty --list >/dev/null
            '';
          }};
        in "${{script}}/bin/local-check-fast";
        meta.description = "Run fast local validation checks";
      }};
      apps.local-check-release = {{
        type = "app";
        program = let
          script = pkgs.writeShellApplication {{
            name = "local-check-release";
            runtimeInputs = with pkgs; [
              cargo-about
              cargo-cyclonedx
              cargo-deny
              cargo-sbom
              cosign
              jq
              minisign
              rustToolchain
            ];
            text = ''
              set -euo pipefail
              version="''${{1:-}}"
              if [ -z "$version" ]; then
                echo "usage: local-check-release <version>" >&2
                exit 2
              fi
              repo="$(git rev-parse --show-toplevel 2>/dev/null || pwd)"
              cd "$repo"
              ${{self.apps.${{system}}.local-check-fast.program}}
              manifest="release/artifacts.json"
              mkdir -p release
              jq -n --arg version "$version" \
                '{{version: $version, artifacts: [], skipped: [], generated_by: "simit local-check-release"}}' \
                > "$manifest.tmp"
              mv "$manifest.tmp" "$manifest"
              manifest_add_file() {{
                path="$1"
                producer="$2"
                [ -f "$path" ] || return 0
                sha256="$(sha256sum "$path" | awk '{{print $1}}')"
                jq --arg path "$path" --arg sha256 "$sha256" --arg producer "$producer" \
                  '.artifacts += [{{path: $path, sha256: $sha256, producer: $producer}}]' \
                  "$manifest" > "$manifest.tmp"
                mv "$manifest.tmp" "$manifest"
              }}
              manifest_skip() {{
                name="$1"
                reason="$2"
                jq --arg name "$name" --arg reason "$reason" \
                  '.skipped += [{{name: $name, reason: $reason}}]' \
                  "$manifest" > "$manifest.tmp"
                mv "$manifest.tmp" "$manifest"
              }}
              if [ -f about-template.hbs ]; then
                cargo about generate --output-file release/THIRD_PARTY_LICENSES.html about-template.hbs
                manifest_add_file release/THIRD_PARTY_LICENSES.html cargo-about
              else
                echo "warning: about-template.hbs not found; skipping cargo-about report" >&2
                manifest_skip cargo-about "about-template.hbs not found"
              fi
              cargo sbom --output-format cyclone_dx_json_1_5 > "release/''${{version}}.cdx.json"
              cargo sbom --output-format spdx_json_2_3 > "release/''${{version}}.spdx.json"
              manifest_add_file "release/''${{version}}.cdx.json" cargo-sbom-cyclonedx
              manifest_add_file "release/''${{version}}.spdx.json" cargo-sbom-spdx
              if [ -n "''${{COSIGN_PRIVATE_KEY:-}}" ]; then
                echo "COSIGN_PRIVATE_KEY present; local release parity will not sign or upload" >&2
              else
                echo "warning: keyless Sigstore and COSIGN_PRIVATE_KEY unavailable locally; skipping local cosign signing" >&2
                manifest_skip cosign "keyless Sigstore and COSIGN_PRIVATE_KEY unavailable locally"
              fi
              if [ -x scripts/release-local-check.sh ]; then
                bash scripts/release-local-check.sh "$version"
              fi
              echo "local release parity dry-run passed for ''${{version}}; no external publish was attempted"
            '';
          }};
        in "${{script}}/bin/local-check-release";
        meta.description = "Run local release parity checks without publishing";
      }};
      apps.local-release-deploy = {{
        type = "app";
        program = let
          script = pkgs.writeShellApplication {{
            name = "local-release-deploy";
            runtimeInputs = with pkgs; [
              git
              jq
            ];
            text = ''
              set -euo pipefail
              version="''${{1:-}}"
              publish_flag="''${{2:-}}"
              publish_version="''${{3:-}}"
              if [ -z "$version" ] || [ "$publish_flag" != "--publish" ] || [ "$publish_version" != "$version" ]; then
                echo "usage: local-release-deploy <version> --publish <version>" >&2
                echo "refusing to publish without an explicit matching confirmation" >&2
                exit 2
              fi
              repo="$(git rev-parse --show-toplevel 2>/dev/null || pwd)"
              cd "$repo"
              ${{self.apps.${{system}}.local-check-release.program}} "$version"
              if ! jq -e --arg version "$version" '.version == $version' release/artifacts.json >/dev/null; then
                echo "release/artifacts.json is missing or does not match version $version" >&2
                exit 1
              fi
              if [ -x scripts/local-release-deploy.sh ]; then
                SIMIT_LOCAL_RELEASE_CHECK_DONE=1 exec bash scripts/local-release-deploy.sh "$version" --publish "$version"
              fi
              echo "local-release-deploy has no project publisher hook at scripts/local-release-deploy.sh" >&2
              echo "Homebrew-capable hooks must build Darwin tarballs and gate tap pushes on HOMEBREW_TAP_TOKEN" >&2
              echo "local-check-release must remain non-publishing: no brew bump, git push, upload, or cargo publish" >&2
              exit 2
            '';
          }};
        in "${{script}}/bin/local-release-deploy";
        meta.description = "Run the guarded local release deployment hook";
      }};
    }});
}}
"#,
    );
    content = content.replace(DEVSHELL_PACKAGES_MARKER, DEVSHELL_PACKAGES);
    content = content.replace("@@MSRV_SHELL@@", &msrv_shell(rust_version, "msrv"));
    insert_template_audit_packages(&mut content, audit_tools);
    content
}

fn insert_template_audit_packages(content: &mut String, audit_tools: AuditTools) {
    if !content.contains("cargo-about") {
        content.insert_str(
            dev_shell_packages_start(content),
            RELEASE_DEV_SHELL_PACKAGES,
        );
    }
    if audit_tools.deny && !content.contains(CARGO_DENY_PACKAGE.trim_end()) {
        content.insert_str(dev_shell_packages_start(content), CARGO_DENY_PACKAGE);
    }
    if audit_tools.audit && !content.contains(CARGO_AUDIT_PACKAGE.trim_end()) {
        content.insert_str(dev_shell_packages_start(content), CARGO_AUDIT_PACKAGE);
    }
    if audit_tools.pyo3 && !content.contains(MATURIN_PACKAGE.trim_end()) {
        content.insert_str(dev_shell_packages_start(content), MATURIN_PACKAGE);
    }
}

fn dev_shell_packages_start(content: &str) -> usize {
    let anchor = "        packages = with pkgs; [\n";
    content
        .find(anchor)
        .map(|index| index + anchor.len())
        .expect("generated flake template has dev shell packages")
}

fn treefmt_nix(languages: Languages, rust_edition: &str) -> String {
    let mut content = String::new();
    // rustfmtPackage comes from the harbor pinned nightly profile via the
    // generated flake (fmtToolchain); never float nightly.latest here, or
    // fleet formatting diverges per project overlay. Python-only modules
    // stay directly importable: no Rust parameter without Rust formatters.
    if languages.rust {
        content.push_str("{rustfmtPackage}: {pkgs, ...}: {\n");
    } else {
        content.push_str("{pkgs, ...}: {\n");
    }
    content.push_str("  projectRootFile = \"flake.nix\";\n");

    if languages.rust {
        content.push_str("\n  programs.rustfmt = {\n");
        content.push_str("    enable = true;\n");
        writeln!(content, "    edition = \"{rust_edition}\";").expect("write");
        content.push_str("    package = rustfmtPackage;\n");
        content.push_str("  };\n");
    }
    if languages.nix {
        content.push_str("\n  programs.alejandra.enable = true;\n");
    }
    if languages.toml {
        content.push_str("\n  programs.taplo.enable = true;\n");
    }
    if languages.uv_python {
        content.push_str("\n  programs.ruff-format.enable = true;\n");
    }
    if languages.yaml || languages.markdown || languages.javascript {
        content.push_str("\n  programs.prettier = {\n");
        content.push_str("    enable = true;\n");
        content.push_str("    package = pkgs.prettier;\n");
        content.push_str("    excludes = [\n");
        content.push_str("      \".crow/**\"\n");
        content.push_str("    ];\n");
        content.push_str("    includes = [\n");
        if languages.markdown {
            content.push_str("      \"*.md\"\n");
            content.push_str("      \"*.markdown\"\n");
        }
        if languages.yaml {
            content.push_str("      \"*.yaml\"\n");
            content.push_str("      \"*.yml\"\n");
        }
        if languages.javascript {
            content.push_str("      \"*.js\"\n");
            content.push_str("      \"*.jsx\"\n");
            content.push_str("      \"*.mjs\"\n");
            content.push_str("      \"*.cjs\"\n");
            content.push_str("      \"*.ts\"\n");
            content.push_str("      \"*.tsx\"\n");
            content.push_str("      \"*.json\"\n");
        }
        content.push_str("    ];\n");
        content.push_str("  };\n");
    }

    if languages.tex {
        content.push_str("\n  settings.formatter.latexindent = {\n");
        content.push_str("    command = \"${pkgs.latexindent}/bin/latexindent\";\n");
        content.push_str("    options = [\"-w\" \"-s\"];\n");
        content.push_str("    includes = [\n");
        content.push_str("      \"*.tex\"\n");
        content.push_str("      \"*.sty\"\n");
        content.push_str("      \"*.cls\"\n");
        content.push_str("      \"*.bib\"\n");
        content.push_str("    ];\n");
        content.push_str("  };\n");
    }

    content.push_str("}\n");
    content
}

fn has_rust_toolchain_hook_package(content: &str) -> bool {
    content.contains("inherit rustToolchain;")
        || content.contains("inherit pkgs rustToolchain;")
        || content.contains("inherit (toolchain) rustToolchain;")
        || content.contains("rustToolchain = toolchain.rustToolchain;")
}

fn has_treefmt_wrapper_argument(content: &str) -> bool {
    content.contains("treefmtWrapper = treefmtEval.config.build.wrapper;")
}

fn has_treefmt_shell_package(content: &str) -> bool {
    use rnix::ast::{Attr, AttrpathValue};

    fn includes_wrapper<T: rnix::ast::AstNode>(value: &T) -> bool {
        value
            .syntax()
            .descendants()
            .filter(|node| node.kind() == rnix::SyntaxKind::NODE_SELECT)
            .any(|select| {
                let tokens: String = select
                    .descendants_with_tokens()
                    .filter_map(rnix::NodeOrToken::into_token)
                    .filter(|token| {
                        !matches!(
                            token.kind(),
                            rnix::SyntaxKind::TOKEN_WHITESPACE | rnix::SyntaxKind::TOKEN_COMMENT
                        )
                    })
                    .map(|token| token.text().to_owned())
                    .collect();
                tokens == "treefmtEval.config.build.wrapper"
            })
    }

    let parsed = rnix::Root::parse(content);
    if !parsed.errors().is_empty() {
        return false;
    }
    parsed
        .syntax()
        .descendants()
        .filter_map(|node| {
            cast_nix_node::<AttrpathValue>(node.clone()).map(|binding| (node, binding))
        })
        .any(|(node, binding)| {
            let Some(Attr::Ident(name)) = binding.attrpath().and_then(|path| path.attrs().last())
            else {
                return false;
            };
            if !matches!(name.to_string().as_str(), "packages" | "extraPackages") {
                return false;
            }
            let in_shell = node.ancestors().any(|node| {
                cast_nix_node::<AttrpathValue>(node)
                    .and_then(|parent| parent.attrpath())
                    .is_some_and(|path| {
                        let name = path.to_string();
                        name == "devShells"
                            || name.starts_with("devShells.")
                            || matches!(name.as_str(), "devShell" | "mkDevShells")
                    })
            });
            if !in_shell {
                return false;
            }
            binding.value().as_ref().is_some_and(includes_wrapper)
        })
}

fn has_pre_commit_check_binding(content: &str) -> bool {
    content.contains("pre-commit-check = git-hooks.lib.${system}.run")
        || ((content.contains("pre-commit-check =") || content.contains("pre-commit-check="))
            && content.contains("git-hooks.lib")
            && content.contains(".run"))
}

fn has_formatter_output(content: &str) -> bool {
    (content.contains("formatter =") || content.contains("formatter."))
        && content.contains("treefmtEval.config.build.wrapper")
}

fn has_formatting_check(content: &str) -> bool {
    (content.contains("formatting =") || content.contains(".formatting ="))
        && content.contains("treefmtEval.config.build.check self")
}

fn has_pre_commit_shell_hook(content: &str) -> bool {
    content.contains("inherit (pre-commit-check) shellHook;")
        || ((content.contains("shellHook =")
            || content.contains("shellHookSuffix =")
            || content.contains("extraShellHook ="))
            && content.contains("pre-commit-check.shellHook"))
}

fn pre_commit_nix(
    languages: Languages,
    rust_version: Option<&str>,
    audit_tools: AuditTools,
    components: &[FlakeComponent],
) -> String {
    let selected = |component: FlakeComponent, detected: bool| {
        if components.is_empty() {
            detected
        } else {
            components.contains(&component)
        }
    };
    let treefmt_selected = selected(FlakeComponent::Treefmt, true);
    let has_rust_component = [
        FlakeComponent::CargoClippy,
        FlakeComponent::CargoMsrv,
        FlakeComponent::CargoAudit,
        FlakeComponent::CargoDeny,
    ]
    .into_iter()
    .any(|component| selected(component, languages.rust));
    // treefmt is the sole formatter: CargoFmt and UvRuffFormat are covered by
    // the configured wrapper, so they must not emit a second hook when
    // treefmt is selected. They remain only as a fallback when treefmt is
    // explicitly disabled.
    let cargo_fmt_fallback =
        selected(FlakeComponent::CargoFmt, languages.rust) && !treefmt_selected;
    let ruff_fmt_fallback =
        selected(FlakeComponent::UvRuffFormat, languages.uv_python) && !treefmt_selected;
    let has_rust_component = has_rust_component || cargo_fmt_fallback;
    let mut content = String::new();
    content.push_str("{\n");
    content.push_str("  pkgs,\n");
    if treefmt_selected {
        content.push_str("  treefmtWrapper,\n");
    }
    if has_rust_component {
        content.push_str("  rustToolchain ? null,\n");
    }
    content.push_str("}: {\n");
    if treefmt_selected {
        content.push_str("  treefmt = {\n");
        content.push_str("    enable = true;\n");
        content.push_str("    name = \"treefmt\";\n");
        content.push_str("    package = treefmtWrapper;\n");
        content.push_str("    entry = \"${treefmtWrapper}/bin/treefmt --ci\";\n");
        content.push_str("    pass_filenames = false;\n");
        content.push_str("  };\n");
    }

    if cargo_fmt_fallback {
        content.push_str("\n  cargo-fmt = {\n");
        content.push_str("    enable = true;\n");
        content.push_str("    name = \"cargo fmt\";\n");
        content.push_str("    entry = \"cargo fmt --all -- --check\";\n");
        content.push_str(
            "    extraPackages = pkgs.lib.optional (rustToolchain != null) rustToolchain;\n",
        );
        content.push_str("    pass_filenames = false;\n");
        content.push_str("  };\n");
    }
    if selected(FlakeComponent::CargoClippy, languages.rust) {
        content.push_str("\n  cargo-clippy = {\n");
        content.push_str("    enable = true;\n");
        content.push_str("    name = \"cargo clippy\";\n");
        content.push_str(
            "    entry = \"cargo clippy --all-targets --all-features -- --deny warnings\";\n",
        );
        content.push_str(
            "    extraPackages = pkgs.lib.optional (rustToolchain != null) rustToolchain;\n",
        );
        content.push_str("    pass_filenames = false;\n");
        content.push_str("  };\n");
    }
    if selected(
        FlakeComponent::CargoMsrv,
        languages.rust && rust_version.is_some(),
    ) && let Some(rust_version) = rust_version
    {
        let toolchain_version = rust_overlay_version(rust_version);
        content.push_str("\n  cargo-msrv = {\n");
        content.push_str("    enable = true;\n");
        content.push_str("    name = \"cargo check MSRV\";\n");
        writeln!(
            content,
            "    entry = \"${{pkgs.rust-bin.stable.\"{toolchain_version}\".default}}/bin/cargo check --workspace --all-features\";"
        ).expect("write");
        writeln!(
            content,
            "    extraPackages = [pkgs.rust-bin.stable.\"{toolchain_version}\".default];"
        )
        .expect("write");
        content.push_str("    pass_filenames = false;\n");
        content.push_str("    stages = [\"pre-push\" \"manual\"];\n");
        content.push_str("  };\n");
    }
    if selected(FlakeComponent::CargoAudit, languages.rust) {
        content.push_str("\n  cargo-audit = {\n");
        content.push_str("    enable = true;\n");
        content.push_str("    name = \"cargo audit\";\n");
        content.push_str("    entry = \"cargo audit\";\n");
        content.push_str("    extraPackages = pkgs.lib.optional (rustToolchain != null) rustToolchain ++ [pkgs.cargo-audit];\n");
        content.push_str("    pass_filenames = false;\n");
        content.push_str("  };\n");
    }
    if selected(
        FlakeComponent::CargoDeny,
        languages.rust && audit_tools.deny,
    ) {
        content.push_str("\n  cargo-deny = {\n");
        content.push_str("    enable = true;\n");
        content.push_str("    name = \"cargo deny\";\n");
        content.push_str("    entry = \"cargo deny check bans licenses sources\";\n");
        content.push_str("    extraPackages = pkgs.lib.optional (rustToolchain != null) rustToolchain ++ [pkgs.cargo-deny];\n");
        content.push_str("    pass_filenames = false;\n");
        content.push_str("  };\n");
    }

    if selected(FlakeComponent::NixFlakeCheck, languages.nix) {
        content.push_str("\n  nix-flake-check = {\n");
        content.push_str("    enable = true;\n");
        content.push_str("    name = \"nix flake check\";\n");
        content.push_str(
            "    entry = \"nix --extra-experimental-features 'nix-command flakes' flake check --cores 0 --max-jobs auto --no-update-lock-file\";\n",
        );
        content.push_str("    extraPackages = [pkgs.nix];\n");
        content.push_str("    pass_filenames = false;\n");
        content.push_str("    stages = [\"manual\"];\n");
        content.push_str("  };\n");
    }

    if ruff_fmt_fallback {
        content.push_str("\n  uv-ruff-format = {\n");
        content.push_str("    enable = true;\n");
        content.push_str("    name = \"uv ruff format\";\n");
        content.push_str("    entry = \"uv run ruff format --check .\";\n");
        content.push_str("    extraPackages = [pkgs.uv];\n");
        content.push_str("    pass_filenames = false;\n");
        content.push_str("  };\n");
    }
    if selected(FlakeComponent::UvMypy, languages.uv_python) {
        content.push_str("\n  uv-mypy = {\n");
        content.push_str("    enable = true;\n");
        content.push_str("    name = \"uv mypy\";\n");
        content.push_str("    entry = \"uv run mypy .\";\n");
        content.push_str("    extraPackages = [pkgs.uv];\n");
        content.push_str("    pass_filenames = false;\n");
        content.push_str("  };\n");
    }

    content.push_str("}\n");
    content
}

pub(super) fn rust_overlay_version(version: &str) -> String {
    match version.matches('.').count() {
        0 => format!("{version}.0.0"),
        1 => format!("{version}.0"),
        _ => version.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::FlakeTargetArg;
    use crate::project::Languages;

    #[test]
    fn custom_treefmt_import_survives_formatter_line_breaks() {
        let binding = "treefmtEval =\n treefmt-nix.lib.evalModule pkgs\n (import ./nix/treefmt.nix { rustfmtPackage = rustToolchain; } { inherit pkgs; }\n // { settings.global.excludes = [\"third_party/**\"]; });";
        assert!(has_treefmt_eval_import(&format!("{{ {binding} }}")));
        assert!(!has_treefmt_eval_import(&format!("{{ # {binding}\n }}")));
        assert!(!has_treefmt_eval_import(&format!("{{ /* {binding} */ }}")));
        assert!(!has_treefmt_eval_import(&format!(
            "{{ {} }}",
            binding.replace("treefmtEval", "unused")
        )));
        assert!(!has_treefmt_eval_import(&format!(
            "{{ {} }}",
            binding.replace("./nix/treefmt.nix", "./other.nix")
        )));
        assert!(!has_treefmt_eval_import(
            "{ treefmtEval = null; unused = import ./nix/treefmt.nix; }"
        ));
        for module in [
            "let unused = import ./nix/treefmt.nix; in {}",
            "{ unused = import ./nix/treefmt.nix; }",
            "(_: {}) (import ./nix/treefmt.nix)",
            "if false then import ./nix/treefmt.nix else {}",
            "with { unused = import ./nix/treefmt.nix; }; {}",
        ] {
            assert!(
                !has_treefmt_eval_import(&format!(
                    "{{ treefmtEval = treefmt-nix.lib.evalModule pkgs ({module}); }}"
                )),
                "{module}"
            );
        }
        for module in [
            "import ./nix/treefmt.nix",
            "let unused = {}; in import ./nix/treefmt.nix",
            "with {}; import ./nix/treefmt.nix",
            "{ ... }: import ./nix/treefmt.nix",
            "if enabled then import ./nix/treefmt.nix else import ./nix/treefmt.nix",
        ] {
            assert!(
                has_treefmt_eval_import(&format!(
                    "{{ treefmtEval = treefmt-nix.lib.evalModule pkgs ({module}); }}"
                )),
                "{module}"
            );
        }
    }

    #[test]
    fn generated_policy_recognition_rejects_disabled_or_commented_coverage() {
        let languages = Languages {
            nix: true,
            uv_python: true,
            ..Languages::default()
        };
        let policy = treefmt_nix(languages, "2024");
        assert!(is_generated_treefmt(
            &format!("# owned policy\n{policy}"),
            &languages,
            "2024"
        ));
        let disabled = policy.replace(
            "programs.ruff-format.enable = true;",
            "programs.ruff-format.enable = false; # programs.ruff-format.enable = true;",
        );
        assert!(!is_generated_treefmt(&disabled, &languages, "2024"));
        let commented = format!("/* {policy} */ {{...}}: {{}}");
        assert!(!is_generated_treefmt(&commented, &languages, "2024"));
        assert!(!is_generated_treefmt(
            "{...}: { imports = [ ./shared.nix ]; }",
            &languages,
            "2024"
        ));
        let rust = Languages {
            rust: true,
            ..Languages::default()
        };
        assert!(!is_generated_treefmt(
            &treefmt_nix(rust, "2021"),
            &rust,
            "2024"
        ));
    }

    #[test]
    fn treefmt_module_takes_rustfmt_package_only_for_rust() {
        let rust = treefmt_nix(
            Languages {
                rust: true,
                nix: true,
                ..Languages::default()
            },
            "2024",
        );
        assert!(rust.starts_with("{rustfmtPackage}: {pkgs, ...}: {"));
        assert!(rust.contains("package = rustfmtPackage;"));
        assert!(!rust.contains("nightly.latest"));

        let python_only = treefmt_nix(
            Languages {
                nix: true,
                toml: true,
                ..Languages::default()
            },
            "2024",
        );
        assert!(python_only.starts_with("{pkgs, ...}: {"));
        assert!(!python_only.contains("rustfmtPackage"));
    }

    #[test]
    fn treefmt_call_module_mismatch_catches_breakage_not_drift() {
        let new_call = "treefmtEval = treefmt-nix.lib.evalModule pkgs (import ./nix/treefmt.nix { rustfmtPackage = fmtToolchain.rustToolchain; });";
        let old_call = "treefmtEval = treefmt-nix.lib.evalModule pkgs (import ./nix/treefmt.nix);";
        let new_module = "{rustfmtPackage}: {pkgs, ...}: {}";
        let old_module = "{pkgs, ...}: {}";
        let rigid_module = "{pkgs}: {}";
        assert!(treefmt_call_module_mismatch(new_call, new_module).is_none());
        assert!(treefmt_call_module_mismatch(old_call, old_module).is_none());
        // Ellipsis accepts extras; it does not supply the required pkgs.
        assert!(treefmt_call_module_mismatch(new_call, old_module).is_some());
        // Old call into a module requiring the parameter always breaks.
        assert!(treefmt_call_module_mismatch(old_call, new_module).is_some());
        // ...unless the module cannot accept extra arguments at all.
        assert!(treefmt_call_module_mismatch(new_call, rigid_module).is_some());
        let multiline = "# shared imports\n{\n harbor-rs,\n rustfmtPackage,\n}: {...}: {}";
        assert!(treefmt_call_module_mismatch(new_call, multiline).is_some());
        assert!(treefmt_call_module_mismatch(old_call, multiline).is_some());
        let optional = "{rustfmtPackage ? null}: {...}: {}";
        assert!(treefmt_call_module_mismatch(new_call, optional).is_none());
        assert!(treefmt_call_module_mismatch(old_call, optional).is_none());
        let misleading = "# {rustfmtPackage} ...\n{pkgs}: { comment = \"...\"; }";
        assert!(!treefmt_module_wants_rustfmt_package(misleading));
        assert!(treefmt_call_module_mismatch(new_call, misleading).is_some());
    }

    #[test]
    fn treefmt_call_arguments_are_bound_to_the_actual_import() {
        let module = "{harbor-rs, rustfmtPackage}: {pkgs, ...}: {}";
        let complete = "{ treefmtEval = evalModule pkgs ((import ./nix/treefmt.nix) { inherit harbor-rs; rustfmtPackage = toolchain; }); }";
        assert!(treefmt_call_module_mismatch(complete, module).is_none());
        let missing = "{ harbor-rs = input; treefmtEval = evalModule pkgs (import ./nix/treefmt.nix { rustfmtPackage = toolchain; }); }";
        assert!(treefmt_call_module_mismatch(missing, module).is_some());
        let decoy = "{ rustfmtPackage = toolchain; treefmtEval = evalModule pkgs (import ./nix/treefmt.nix); }";
        assert!(!flake_passes_rustfmt_package(decoy));
        assert!(treefmt_call_module_mismatch(decoy, "{rustfmtPackage}: {...}: {}").is_some());
        let unknown = "{ treefmtEval = evalModule pkgs (import ./nix/treefmt.nix arguments); }";
        assert!(treefmt_call_module_mismatch(unknown, module).is_some());
        let extra = "{ treefmtEval = evalModule pkgs (import ./nix/treefmt.nix { inherit rustfmtPackage typo; }); }";
        assert!(treefmt_call_module_mismatch(extra, "{rustfmtPackage}: {...}: {}").is_some());
        let defaulted = "{harbor-rs ? null, rustfmtPackage}: {...}: {}";
        assert!(treefmt_call_module_mismatch(missing, defaulted).is_none());
        assert!(treefmt_call_module_mismatch(decoy, "{harbor-rs}: {...}: {}").is_some());
        let multiple = "{ a = import ./nix/treefmt.nix { inherit rustfmtPackage; }; b = import ./nix/treefmt.nix {}; }";
        assert!(!flake_passes_rustfmt_package(multiple));
        assert!(treefmt_call_module_mismatch(multiple, "{rustfmtPackage}: {...}: {}").is_some());
        assert!(
            treefmt_call_module_mismatch("{ note = \"import ./nix/treefmt.nix\"; }", module)
                .is_some()
        );
    }

    const OLD_WIRED_FLAKE: &str = r#"{
  description = "demo";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    flake-utils.url = "github:numtide/flake-utils";
    treefmt-nix.url = "github:numtide/treefmt-nix";
    git-hooks.url = "github:cachix/git-hooks.nix";
  };

  outputs = {
    self,
    nixpkgs,
    flake-utils,
    rs-harbor,
    treefmt-nix,
    git-hooks,
    ...
  }:
    {
      packages.default = package;
      formatter = treefmtEval.config.build.wrapper;
      checks = {
        default = package;
        formatting = treefmtEval.config.build.check self;
      };
      devShells.default = {
        packages = [ pre-commit treefmtEval.config.build.wrapper ] ++ pre-commit-check.enabledPackages;
        shellHook = pre-commit-check.shellHook;
      };
      legacyPackages = let
        pkgs = import nixpkgs { inherit system; };
        toolchain = rs-harbor.lib.mkToolchain {inherit pkgs;};
        inherit (toolchain) craneLib rustToolchain;
        src = craneLib.cleanCargoSource ./.;
        commonArgs = { inherit src; strictDeps = true; };
        cargoArtifacts = craneLib.buildDepsOnly commonArgs;
        package = craneLib.buildPackage (commonArgs // {inherit cargoArtifacts;});
        treefmtEval = treefmt-nix.lib.evalModule pkgs (import ./nix/treefmt.nix);
        pre-commit-check = git-hooks.lib.${system}.run {
          src = ./.;
          hooks = import ./nix/pre-commit.nix {
            inherit pkgs;
            treefmtWrapper = treefmtEval.config.build.wrapper;
            inherit rustToolchain;
          };
        };
      in {
        inherit package;
      };
    };
}
"#;

    const NEW_MODULE: &str = "{rustfmtPackage}: {pkgs, ...}: {}";

    #[test]
    fn treefmt_wrapper_must_belong_to_shell_packages() {
        for key in ["packages", "extraPackages"] {
            let decoy = format!(
                "{{ {key} = [treefmtEval.config.build.wrapper]; devShells.default = {{ packages = []; }}; }}"
            );
            assert!(!has_treefmt_shell_package(&decoy));
            let shell = format!(
                "{{ devShells.default = pkgs.mkShell {{ {key} = [treefmtEval.config.build.wrapper]; }}; }}"
            );
            assert!(has_treefmt_shell_package(&shell));
        }
        assert!(has_treefmt_shell_package(
            "{ devShells = (harbor.lib.rust.mkDevShells { extraPackages = [treefmtEval.config.build.wrapper]; }) // {}; }"
        ));
        assert!(has_treefmt_shell_package(
            "{ devShells.default.packages = [treefmtEval.config.build.wrapper]; }"
        ));
    }

    #[test]
    fn migrate_treefmt_call_upgrades_bare_call_site() {
        fn indent_of(line: &str) -> &str {
            &line[..line.len() - line.trim_start().len()]
        }
        let mut patched = OLD_WIRED_FLAKE.to_owned();
        migrate_treefmt_call(&mut patched).unwrap();
        assert!(patched.contains(
            "(import ./nix/treefmt.nix { rustfmtPackage = fmtToolchain.rustToolchain; })"
        ));
        assert!(!patched.contains("(import ./nix/treefmt.nix)"));
        assert_eq!(patched.matches("treefmtEval =").count(), 1);
        assert_eq!(patched.matches("fmtToolchain =").count(), 1);
        // The binding lands on the line immediately before its use with
        // matching indentation, so canonically generated flakes keep
        // matching HOOK_BINDINGS verbatim downstream.
        let lines: Vec<&str> = patched.lines().collect();
        let binding_line = lines
            .iter()
            .position(|line| line.trim_start().starts_with("fmtToolchain ="))
            .expect("migrated flake has a fmtToolchain binding");
        let call_line = lines
            .iter()
            .position(|line| line.contains("rustfmtPackage = fmtToolchain.rustToolchain"))
            .expect("migrated flake has a pinned call site");
        assert_eq!(binding_line + 1, call_line);
        assert_eq!(indent_of(lines[binding_line]), indent_of(lines[call_line]));
        // Idempotent: a second pass changes nothing.
        let mut twice = patched.clone();
        migrate_treefmt_call(&mut twice).unwrap();
        assert_eq!(patched, twice);
        // The migrated flake agrees with the fresh module shape.
        assert!(treefmt_call_module_mismatch(&patched, NEW_MODULE).is_none());
    }

    #[test]
    fn migrate_treefmt_call_leaves_new_shape_alone() {
        let mut patched = OLD_WIRED_FLAKE
            .replace("(import ./nix/treefmt.nix)", "(import ./nix/treefmt.nix { rustfmtPackage = fmtToolchain.rustToolchain; })")
            .replace(
                "inherit (toolchain) craneLib rustToolchain;",
                "inherit (toolchain) craneLib rustToolchain;\n        fmtToolchain = rs-harbor.lib.mkToolchain {inherit pkgs; toolchainProfile = \"nightly\";};",
            );
        let before = patched.clone();
        migrate_treefmt_call(&mut patched).unwrap();
        assert_eq!(patched, before);
    }

    #[test]
    fn patch_existing_migrates_old_wired_flake_for_rust() {
        let patched = patch_existing(OLD_WIRED_FLAKE, AuditTools::default(), true).unwrap();
        assert!(treefmt_call_module_mismatch(&patched, NEW_MODULE).is_none());
        assert_eq!(patched.matches("treefmtEval =").count(), 1);
    }

    #[test]
    fn patch_existing_keeps_the_projects_rust_library_namespace() {
        for library in ["harbor.lib.rust", "harbor-rs.lib", "rs-harbor.lib"] {
            let original = OLD_WIRED_FLAKE.replace("rs-harbor.lib", library);
            let patched = patch_existing(&original, AuditTools::default(), true).unwrap();
            assert!(patched.contains(&format!("fmtToolchain = {library}.mkToolchain")));
            assert_eq!(patched.matches("treefmtEval =").count(), 1);
            assert_eq!(
                patched,
                patch_existing(&patched, AuditTools::default(), true).unwrap()
            );
        }
    }

    #[test]
    fn rust_library_resolution_ignores_comments_strings_and_unused_bindings() {
        for library in ["harbor.lib.rust", "harbor-rs.lib", "rs-harbor.lib"] {
            let original = OLD_WIRED_FLAKE.replace("rs-harbor.lib", library)
                .replace("pkgs = import nixpkgs { inherit system; };", "# harbor.lib.rust and harbor-rs.lib are migration notes\n        unusedNote = \"harbor.lib.rust\";\n        unusedLibrary = harbor.lib.rust;\n        pkgs = import nixpkgs { inherit system; };");
            let patched = patch_existing(&original, AuditTools::default(), true).unwrap();
            assert!(
                patched.contains(&format!("fmtToolchain = {library}.mkToolchain")),
                "{patched}"
            );
            assert_eq!(
                patched,
                patch_existing(&patched, AuditTools::default(), true).unwrap()
            );
        }
    }

    #[test]
    fn rust_library_resolution_obeys_nonrecursive_and_recursive_scope() {
        for (recursive, library) in [("", "rs-harbor.lib"), ("rec", "harbor.lib.rust")] {
            let source = format!(
                "let toolchain = rs-harbor.lib.mkToolchain {{}}; in {recursive} {{ toolchain = harbor.lib.rust.mkToolchain {{}}; treefmtEval = null; }}"
            );
            assert_eq!(
                fmt_toolchain_binding(&source, "treefmtEval").unwrap(),
                FMT_TOOLCHAIN_BINDING.replace("rs-harbor.lib", library)
            );
        }
    }

    #[test]
    fn patch_existing_leaves_bare_call_alone_without_rust() {
        let patched = patch_existing(OLD_WIRED_FLAKE, AuditTools::default(), false).unwrap();
        assert!(patched.contains("(import ./nix/treefmt.nix)"));
        assert!(!patched.contains("fmtToolchain ="));
    }

    #[test]
    fn patch_existing_refuses_migration_without_anchor() {
        // Bare call present but no treefmtEval binding line to anchor the
        // fmtToolchain insert (e.g. renamed binding): refuse loudly instead
        // of writing a half-migrated flake.
        let odd = "{\n  x = (import ./nix/treefmt.nix);\n}\n";
        let err = patch_existing(odd, AuditTools::default(), true).unwrap_err();
        assert!(err.to_string().contains("fmtToolchain"));
    }

    #[test]
    fn patch_existing_refuses_treefmt_eval_without_pre_commit() {
        // Inserting a second treefmtEval binding would break evaluation;
        // a lone treefmtEval without its pre-commit companion is refused.
        let mut lone = OLD_WIRED_FLAKE.to_owned();
        lone = lone.replace(
            "        pre-commit-check = git-hooks.lib.${system}.run {",
            "        other = 1;\n        dropped-pre-commit-check = git-hooks.lib.${system}.run {",
        );
        let err = patch_existing(&lone, AuditTools::default(), true).unwrap_err();
        assert!(err.to_string().contains("pre-commit-check"));
    }

    #[test]
    fn single_target_template_is_unchanged_by_cross_support() {
        let flake = template(
            AuditTools {
                audit: true,
                deny: false,
                pyo3: false,
            },
            None,
            HarborContractVersion::V1Inline,
        );
        // Every generated Rust flake consumes the canonical rs-harbor cache
        // contract, while the single-target path remains non-cross.
        assert!(flake.contains("package = craneLib.buildPackage"));
        assert!(flake.contains("packages.default = package;"));
        assert!(!flake.contains("mkCrossPackages"));
        assert!(flake.contains("toolchain = harbor.lib.rust.mkToolchain {inherit pkgs;};"));
        assert!(flake.contains("package = craneLib.buildPackage"));
        assert!(!flake.contains("harbor.lib.rust.mkBuildCachePolicy"));
        assert!(flake.contains("cargo-about"));
        assert!(flake.contains("cargo-audit"));
        assert!(flake.contains("cargo-deny"));
        assert!(flake.contains("cargo-sbom"));
        assert!(flake.contains("file"));
        assert!(flake.contains("gnutar"));
        assert!(flake.contains("gzip"));
        assert!(flake.contains("zip"));
        assert!(flake.contains("apps.local-check-fast"));
        assert!(flake.contains("apps.local-check-release"));
        assert!(flake.contains("apps.local-release-deploy"));
        assert!(flake.contains("meta.description = \"Run fast local validation checks\";"));
        assert!(flake.contains(
            "meta.description = \"Run local release parity checks without publishing\";"
        ));
        assert!(
            flake.contains("meta.description = \"Run the guarded local release deployment hook\";")
        );
        assert!(flake.contains("no external publish was attempted"));
        assert!(flake.contains("release/artifacts.json"));
        assert!(flake.contains("generated_by: \"simit local-check-release\""));
        assert!(flake.contains("scripts/release-local-check.sh"));
        assert!(flake.contains("scripts/local-release-deploy.sh"));
        assert!(flake.contains("local-release-deploy <version> --publish <version>"));
        assert!(flake.contains("project publisher hook"));
        assert!(flake.contains("Homebrew-capable hooks must build Darwin tarballs"));
        assert!(flake.contains("gate tap pushes on HOMEBREW_TAP_TOKEN"));
        assert!(flake.contains("local-check-release must remain non-publishing"));
        assert!(!flake.contains("nix run '.#rs-harbor' -- brew bump"));
        assert!(!flake.contains("debootstrap"));
        assert!(!flake.contains("copr-cli build"));
        assert!(!flake.contains("choco push"));
        assert!(!flake.contains("cargo publish -p"));
    }

    /// Bidirectional rs-harbor ↔ simit contract test.
    ///
    /// This test verifies that the cross-compilation flake template calls
    /// rs-harbor's `mkDevShells` with the parameters rs-harbor now expects
    /// (packages list, extraShellHook, checks).  The rs-harbor side of the
    /// contract is enforced by rs-harbor's own `checks.nix`:
    ///
    ///   - `mkDevShells-accepts-simit-parameters` — mkDevShells accepts
    ///     the full package set simit passes
    ///   - `mkDevShells-audit-tools-in-path` — cargo-audit, cargo-deny
    ///     resolve and land on PATH
    ///
    /// If this test fails, simit's generated cross-template expects an API
    /// shape that rs-harbor's mkDevShells no longer supports.
    #[test]
    fn cross_template_with_all_targets_pins_the_shared_contract() {
        let flake = cross_template(
            &FlakeTargetArg::all(),
            AuditTools {
                audit: true,
                deny: true,
                pyo3: false,
            },
        );

        // rs-harbor input and follows wiring.
        assert!(flake.contains(&format!(
            "harbor.url = \"git+https://github.com/caniko/harbor.git?ref=feat/harbor-monorepo-components&rev={HARBOR_REV}\";"
        )));
        assert!(flake.contains("nixpkgs.follows = \"harbor/nixpkgs\";"));
        assert!(flake.contains("rust-overlay.follows = \"harbor/rust-overlay\";"));
        assert!(flake.contains("crane.follows = \"harbor/crane\";"));
        assert!(flake.contains("flake-utils.url = \"github:numtide/flake-utils\";"));

        // Toolchain + cross + mkCrossPackages call with the exact argument set.
        assert!(flake.contains("toolchain = harbor.lib.rust.mkToolchain {inherit pkgs;};"));
        assert!(flake.contains("cross = harbor.lib.rust.mkCross {inherit pkgs system;};"));
        assert!(flake.contains("harbor.lib.rust.mkCrossPackages {"));
        assert!(flake.contains("inherit pkgs cross pname commonArgs;"));
        assert!(flake.contains("inherit (toolchain) craneLib buildCache;"));

        // Full canonical target list.
        assert!(flake.contains(
            "targets = [\"native\" \"aarch64-linux\" \"windows\" \"darwin-x86_64\" \"darwin-aarch64\"];"
        ));

        // Native package is the default.
        assert!(flake.contains("default = crossPackages.${pname};"));

        // Dev shells via rs-harbor and treefmt/git-hooks wiring preserved.
        assert!(flake.contains("harbor.lib.rust.mkDevShells {"));
        assert!(flake.contains("cargo-audit"));
        assert!(flake.contains("cargo-deny"));
        assert!(flake.contains("cargo-about"));
        assert!(flake.contains("cargo-sbom"));
        assert!(flake.contains("file"));
        assert!(flake.contains("gnutar"));
        assert!(flake.contains("gzip"));
        assert!(flake.contains("zip"));
        assert!(flake.contains("apps.local-check-fast"));
        assert!(flake.contains("apps.local-check-release"));
        assert!(flake.contains("apps.local-release-deploy"));
        assert!(flake.contains("meta.description = \"Run fast local validation checks\";"));
        assert!(flake.contains(
            "meta.description = \"Run local release parity checks without publishing\";"
        ));
        assert!(
            flake.contains("meta.description = \"Run the guarded local release deployment hook\";")
        );
        assert!(flake.contains("no external publish was attempted"));
        assert!(flake.contains("release/artifacts.json"));
        assert!(flake.contains("generated_by: \"simit local-check-release\""));
        assert!(flake.contains("scripts/release-local-check.sh"));
        assert!(flake.contains("scripts/local-release-deploy.sh"));
        assert!(flake.contains("local-release-deploy <version> --publish <version>"));
        assert!(flake.contains("project publisher hook"));
        assert!(flake.contains("Homebrew-capable hooks must build Darwin tarballs"));
        assert!(flake.contains("gate tap pushes on HOMEBREW_TAP_TOKEN"));
        assert!(flake.contains("local-check-release must remain non-publishing"));
        assert!(!flake.contains("nix run '.#rs-harbor' -- brew bump"));
        assert!(!flake.contains("debootstrap"));
        assert!(!flake.contains("copr-cli build"));
        assert!(!flake.contains("choco push"));
        assert!(!flake.contains("cargo publish -p"));
        assert!(flake.contains(
            "treefmtEval = treefmt-nix.lib.evalModule pkgs (import ./nix/treefmt.nix { rustfmtPackage = fmtToolchain.rustToolchain; });"
        ));
        assert!(flake.contains(
            "fmtToolchain = harbor.lib.rust.mkToolchain {inherit pkgs; toolchainProfile = \"nightly\";};"
        ));

        // Correct, current canix key plus cache.nixos.org key; not the stale key.
        assert!(flake.contains(CANIX_CACHE_KEY));
        assert!(flake.contains("canix:lPzPzKrmYqW5Rxa5r0uQWvCqD3S5nx0h2eCy7XD5JM8="));
        assert!(flake.contains(NIXOS_CACHE_KEY));
        assert!(flake.contains("https://attic.candee.baby/canix"));
        assert!(!flake.contains("uqr0"));

        // The cross flake still wires treefmt + pre-commit hooks through the
        // rs-harbor dev shell (cross-mode drift is exact-match, so this uses
        // the mkDevShells `extraShellHook` argument rather than the bare
        // `shellHook` the single-target path emits).
        assert!(flake.contains("pre-commit-check.enabledPackages"));
        assert!(flake.contains("extraShellHook = pre-commit-check.shellHook;"));
    }

    #[test]
    fn cross_template_respects_requested_subset_and_ordering() {
        // CLI order is windows-then-native, but canonical order must win.
        let flake = cross_template(
            &[FlakeTargetArg::Windows, FlakeTargetArg::Native],
            AuditTools {
                audit: true,
                deny: false,
                pyo3: false,
            },
        );
        assert!(flake.contains("targets = [\"native\" \"windows\"];"));
        // Native present -> default is the native attr.
        assert!(flake.contains("default = crossPackages.${pname};"));
        assert!(!flake.contains("darwin"));
        assert!(!flake.contains("aarch64-linux"));
    }

    #[test]
    fn cross_template_default_falls_back_to_first_non_native_target() {
        let flake = cross_template(
            &[FlakeTargetArg::Windows, FlakeTargetArg::Aarch64Linux],
            AuditTools {
                audit: true,
                deny: false,
                pyo3: false,
            },
        );
        assert!(flake.contains("targets = [\"aarch64-linux\" \"windows\"];"));
        // No native target -> default is the first canonical non-native attr.
        assert!(flake.contains("default = crossPackages.\"${pname}-aarch64-linux\";"));
    }

    #[test]
    fn generic_treefmt_wires_javascript_and_tex() {
        let languages = Languages {
            nix: true,
            javascript: true,
            tex: true,
            ..Languages::default()
        };
        let content = treefmt_nix(languages, "2024");
        assert!(content.contains("programs.alejandra.enable = true;"));
        assert!(content.contains("\"*.ts\""));
        assert!(content.contains("\"*.json\""));
        assert!(content.contains("latexindent"));
        assert!(is_generated_treefmt(&content, &languages, "2024"));
    }

    #[test]
    fn semantic_pre_commit_check_respects_selected_components() {
        let languages = Languages {
            nix: true,
            uv_python: true,
            ..Languages::default()
        };
        let components = [FlakeComponent::Treefmt, FlakeComponent::NixFlakeCheck];
        let content = pre_commit_nix(languages, None, AuditTools::default(), &components);

        assert!(has_required_pre_commit_with_components(
            &content,
            &languages,
            None,
            AuditTools::default(),
            &components,
        ));
        assert!(!content.contains("uv-ruff-format"));
        assert!(!content.contains("uv-mypy"));

        let missing_treefmt = content.replace("  treefmt = {", "  removed-treefmt = {");
        assert!(!has_required_pre_commit_with_components(
            &missing_treefmt,
            &languages,
            None,
            AuditTools::default(),
            &components,
        ));
    }

    #[test]
    fn dev_partition_wiring_recognizes_dev_flake_inputs() {
        let flake = r#"{
  inputs = {
    harbor-rs.url = "github:caniko/harbor-rs/a65fc1b30ae9cd9bce0eab45d9fcb1f0c4cc2d2a";
    flake-parts.follows = "harbor-rs/flake-parts";
  };
  outputs = inputs @ { self, nixpkgs, flake-parts, ... }:
    flake-parts.lib.mkFlake {inherit inputs;} {
      imports = [flake-parts.flakeModules.partitions];
      partitions.dev = {
        extraInputsFlake = ./dev;
        module = {inputs, ...}: {
          perSystem = {system, ...}: let
            treefmtEval = inputs.treefmt-nix.lib.evalModule pkgs (import ./nix/treefmt.nix {rustfmtPackage = toolchain.rustToolchain;});
            pre-commit-check = inputs.git-hooks.lib.${system}.run {
              src = ./.;
              hooks = import ./nix/pre-commit.nix {
                inherit pkgs;
                treefmtWrapper = treefmtEval.config.build.wrapper;
                inherit (toolchain) rustToolchain;
              };
            };
          in {
            formatter = treefmtEval.config.build.wrapper;
            checks.formatting = treefmtEval.config.build.check self;
            devShells.default = pkgs.mkShell {
              packages = [
                treefmtEval.config.build.wrapper
                pkgs.cargo-audit
                pkgs.cargo-deny
                pkgs.pre-commit
              ] ++ pre-commit-check.enabledPackages;
              inherit (pre-commit-check) shellHook;
            };
          };
        };
      };
    };
}"#;
        let dev_flake = r#"{
  inputs = {
    treefmt-nix.url = "github:numtide/treefmt-nix";
    git-hooks.url = "github:cachix/git-hooks.nix";
  };
  outputs = _: {};
}"#;
        let audit_tools = AuditTools {
            audit: true,
            deny: true,
            pyo3: false,
        };
        assert!(has_required_wiring_with_dev_flake(
            flake,
            Some(dev_flake),
            audit_tools,
        ));
        assert!(!has_required_wiring_with_dev_flake(
            flake,
            None,
            audit_tools,
        ));
        assert!(!has_required_wiring_with_dev_flake(
            flake,
            Some("{ inputs.treefmt-nix.url = \"github:numtide/treefmt-nix\"; outputs = _: {}; }"),
            audit_tools,
        ));
        assert!(has_treefmt_eval_import(flake));
        let custom = FlakeConfig {
            backend: FlakeBackend::Generic,
            ..FlakeConfig::default()
        };
        assert_eq!(
            custom_wiring_mismatches_with_dev_flake(flake, Some(dev_flake), &custom, false),
            Vec::<String>::new(),
        );
        assert_eq!(
            custom_wiring_mismatches_with_dev_flake(flake, None, &custom, false),
            vec![
                "flake.nix custom mode: missing treefmt-nix input",
                "flake.nix custom mode: missing git-hooks input",
            ],
        );
    }
}
