//! Opt-in Nix groups keep shared dependencies on one runner and retain each gate.
use super::consolidation::{push_k8s_extra_setup_steps_with_context, resolve_installable_system};
use super::k8s_profile::{
    K8sProfileContext, env_references_secrets, hosted_ubuntu_fallback, is_kvm_installable,
    is_legacy_docker_command, is_oci_installable, partition_hosted_cargo_jobs_clamp_map,
    push_daemonless_oci_steps_for_groups, push_hosted_cargo_jobs_clamp_step, push_k8s_concurrency,
    push_k8s_kvm_steps, push_k8s_nix_setup_steps, push_quarantined_nar_output_step,
    system_leg_runs_on, text_references_secrets, validate_qualification_workflow_security,
};
use super::step_conditions::cache_action;
use super::{
    CHECKOUT_COMPAT_VERSION, CHECKOUT_VERSION, GeneratedFile, NixSetupActionRef, PathBuf, Platform,
    ResolvedRunner, Result, StepCondition, nix_build_action_version, nix_dependencies,
    push_action_uses, push_ci_branches, push_docs_gate_job, push_docs_gate_keys,
    push_extra_setup_steps_with_context, push_generated_workflow_header, push_hosted_kvm_step,
    push_independent_source_concurrency, push_install_nix_step_with_cache,
    push_native_nix_runner_step_with_context, push_required_env_step_with_context,
    push_required_secrets_header, push_source_head_checkout_with_version, runs_on, shell_word,
    yaml_double_quote, yaml_json_scalar,
};
use crate::config::NixBuildConfig;
use anyhow::ensure;
use std::collections::BTreeMap;
use std::fmt::Write as _;

#[allow(
    clippy::too_many_arguments,
    reason = "Mirror grouped Nix build inputs plus optional K8s runner profile context"
)]
pub(super) fn render_with_k8s(
    runner: &ResolvedRunner,
    installables: &[String],
    extra_setup: &[String],
    substituters: &[String],
    trusted_public_keys: &[String],
    options: &NixBuildConfig,
    nix_setup: Option<&NixSetupActionRef>,
    k8s: Option<K8sProfileContext>,
) -> Result<GeneratedFile> {
    let native_runners = !options.system_runners.is_empty();
    if native_runners {
        for members in options.groups.values() {
            let system = options.group_system(members)?;
            ensure!(
                matches!(system, "x86_64-linux" | "aarch64-linux" | "aarch64-darwin"),
                "unsupported grouped engine runner: {system} has no immutable engine package"
            );
        }
    } else {
        let macos = runner
            .labels
            .iter()
            .any(|label| label.eq_ignore_ascii_case("macos"));
        ensure!(
            !runner.labels.iter().any(|label| {
                label.starts_with("windows-")
                    || label == "macos-13"
                    || label.starts_with("macos-")
                        && (label.ends_with("-intel") || label.ends_with("-large"))
                    || macos && (label.eq_ignore_ascii_case("x64") || label == "x86_64")
            }),
            "unsupported grouped engine runner: only x86_64-linux, aarch64-linux and aarch64-darwin have an immutable engine package"
        );
    }
    let mut workflow = String::new();
    push_generated_workflow_header(&mut workflow);
    push_required_secrets_header(&mut workflow, &options.required_secrets);
    workflow.push_str("name: Nix installable builds\n\non:\n  push:\n");
    push_ci_branches(&mut workflow, &options.push_branches);
    // Branch-only push triggers keep their existing tag exclusion.
    let explicitly_branch_only = !options.separate_events
        && options.push_branches.is_empty()
        && options.push_tags.is_empty();
    if explicitly_branch_only {
        workflow.push_str("    tags-ignore: [\"**\"]\n");
    }
    if !options.push_tags.is_empty() {
        workflow.push_str("    tags:\n");
        for pattern in &options.push_tags {
            writeln!(workflow, "      - \"{}\"", yaml_double_quote(pattern)).expect("write");
        }
    }
    workflow
        .push_str("  pull_request:\n  workflow_dispatch:\n\npermissions:\n  contents: read\n\n");
    if k8s.is_some() {
        push_k8s_concurrency(&mut workflow);
    } else {
        push_independent_source_concurrency(&mut workflow);
    }
    let legacy_docker = extra_setup
        .iter()
        .chain(&options.extra_setup)
        .chain(&options.post_build)
        .chain(&options.post_build_always)
        .any(|s| is_legacy_docker_command(s));
    let job_k8s = if legacy_docker { None } else { k8s };
    let any_classified_kvm = installables
        .iter()
        .any(|inst| is_kvm_installable(inst, &options.kvm_installables));
    let group_is_kvm = |members: &[String]| -> bool {
        members.iter().any(|inst| {
            let system = resolve_installable_system(inst, options)
                .unwrap_or_else(|| "x86_64-linux".to_owned());
            system == "x86_64-linux"
                && (is_kvm_installable(inst, &options.kvm_installables)
                    || (options.kvm && !any_classified_kvm))
        })
    };
    let any_k8s_kvm_group =
        job_k8s.is_some() && options.groups.values().any(|members| group_is_kvm(members));
    let k8s_matrix_runner = job_k8s.is_some();
    let env_pairs: Vec<(String, String)> = options
        .extra_env
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    let job_has_secrets = !options.required_secrets.is_empty()
        || env_references_secrets(&env_pairs)
        || extra_setup
            .iter()
            .chain(&options.extra_setup)
            .chain(&options.post_build)
            .chain(&options.post_build_always)
            .any(|s| text_references_secrets(s));
    let mut hosted_jobs_clamp: Option<String> = None;
    let mut filtered_options_storage;
    let producer_options = if job_k8s.is_some() {
        let (remaining, clamp) = partition_hosted_cargo_jobs_clamp_map(&options.extra_env);
        hosted_jobs_clamp = clamp;
        if hosted_jobs_clamp.is_some() {
            filtered_options_storage = options.clone();
            filtered_options_storage.extra_env = remaining;
            &filtered_options_storage
        } else {
            options
        }
    } else {
        options
    };
    write!(
        workflow,
        "jobs:\n  build:\n    name: build (${{{{ matrix.group }}}})\n    runs-on: {}\n",
        if native_runners || k8s_matrix_runner {
            "${{ matrix.runner }}".to_owned()
        } else {
            runs_on(runner)
        }
    )
    .expect("write");
    let build_needs = if options.dependency_installables.is_empty() {
        Vec::new()
    } else {
        vec!["dependencies"]
    };
    push_docs_gate_keys(&mut workflow, Platform::Github, &build_needs);
    if let Some(timeout) = options.timeout_minutes {
        writeln!(workflow, "    timeout-minutes: {timeout}").expect("write");
    }
    write!(
        workflow,
        "    strategy:\n      fail-fast: false\n      max-parallel: {}\n      matrix:\n        include:\n",
        options.max_parallel.unwrap_or(2)
    ).expect("write");
    for (name, members) in &options.groups {
        write!(
            workflow,
            "          - group: \"{}\"\n            installables: {}\n",
            yaml_double_quote(name),
            yaml_json_scalar(&serde_json::to_string(members)?)
        )
        .expect("write");
        if let Some(job_k8s) = job_k8s {
            let is_kvm = group_is_kvm(members);
            if native_runners {
                let system = options.group_system(members)?;
                let row_runner = system_leg_runs_on(
                    system,
                    &options.system_runners[system],
                    is_kvm,
                    job_k8s.allow_public_k8s_pool,
                    job_has_secrets,
                );
                write!(
                    workflow,
                    "            system: \"{}\"\n            runner: \"{}\"\n",
                    yaml_double_quote(system),
                    yaml_double_quote(&row_runner)
                )
                .expect("write");
            } else {
                let inferred_system = members
                    .first()
                    .and_then(|m| resolve_installable_system(m, options))
                    .unwrap_or_else(|| "x86_64-linux".to_owned());
                let fallback = hosted_ubuntu_fallback(runner);
                let row_runner = system_leg_runs_on(
                    &inferred_system,
                    fallback,
                    is_kvm,
                    job_k8s.allow_public_k8s_pool,
                    job_has_secrets,
                );
                writeln!(
                    workflow,
                    "            runner: \"{}\"",
                    yaml_double_quote(&row_runner)
                )
                .expect("write");
            }
            if any_k8s_kvm_group || options.kvm {
                writeln!(workflow, "            kvm: \"{is_kvm}\"").expect("write");
            }
        } else if native_runners {
            let system = options.group_system(members)?;
            write!(
                workflow,
                "            system: \"{}\"\n            runner: \"{}\"\n",
                yaml_double_quote(system),
                yaml_double_quote(&options.system_runners[system])
            )
            .expect("write");
        }
    }
    // Producer shell startup files/configuration cannot participate in bootstrap.
    workflow
        .push_str("    env:\n      NIX_CONFIG: \"experimental-features = nix-command flakes\"\n");
    workflow.push_str("    steps:\n");
    push_source_head_checkout_with_version(
        &mut workflow,
        nix_build_action_version(runner, options, CHECKOUT_VERSION, CHECKOUT_COMPAT_VERSION),
    );
    workflow.push_str("      - name: Prepare Nix build evidence\n        run: |\n          SIMIT_NIX_BUILD_RESULTS=\"$RUNNER_TEMP/simit-nix-build-${{ strategy.job-index }}\"\n          mkdir -p \"$SIMIT_NIX_BUILD_RESULTS\"\n          printf '%s\\n' \"SIMIT_NIX_BUILD_RESULTS=$SIMIT_NIX_BUILD_RESULTS\" >> \"$GITHUB_ENV\"\n          git rev-parse HEAD > \"$SIMIT_NIX_BUILD_RESULTS/revision\"\n");
    if let Some(jobs) = &hosted_jobs_clamp {
        push_hosted_cargo_jobs_clamp_step(&mut workflow, jobs);
    }
    if job_k8s.is_some() {
        push_k8s_nix_setup_steps(&mut workflow, substituters, trusted_public_keys, nix_setup);
    } else {
        push_install_nix_step_with_cache(
            &mut workflow,
            Platform::Github,
            substituters,
            trusted_public_keys,
            nix_setup,
        );
    }
    if native_runners {
        push_native_nix_runner_step_with_context(&mut workflow, |w| {
            w.push_str("          BASH_ENV: ''\n          ENV: ''\n");
            for key in ["NIX_CONFIG", "NIX_USER_CONF_FILES", "NIX_PATH"] {
                if let Some(value) = options.extra_env.get(key) {
                    writeln!(w, "          {key}: {}", yaml_json_scalar(value)).expect("write");
                }
            }
        });
    }
    // Enrollment is administrator-owned. Never build the engine from the producer
    // checkout or silently resolve a moving branch when the pin is absent. A
    // committed fallback serves runs without repository variables (fork PRs),
    // which already execute their own head's workflow file.
    let revision = match &options.engine_revision {
        Some(revision) => format!("(vars.SIMIT_CI_ENGINE_REVISION || '{revision}')"),
        None => "vars.SIMIT_CI_ENGINE_REVISION".to_owned(),
    };
    push_engine_cache_restore(&mut workflow, &revision);
    write!(
        workflow,
        "      - name: Provision grouped-build Rust engine\n        shell: bash\n        env:\n          SIMIT_CI_ENGINE_REVISION: ${{{{ {revision} }}}}\n"
    ).expect("write");
    workflow.push_str(r#"          BASH_ENV: ''
          ENV: ''
          NIX_CONFIG: 'experimental-features = nix-command flakes'
          NIX_USER_CONF_FILES: /dev/null
          NIX_PATH: ''
        run: |
          [[ "$SIMIT_CI_ENGINE_REVISION" =~ ^[0-9a-f]{40}$ ]] || { echo 'Enroll an immutable SIMIT_CI_ENGINE_REVISION containing ci nix-group' >&2; exit 1; }
          case "$(uname -s):$(uname -m)" in
            Linux:x86_64|Linux:aarch64|Linux:arm64|Darwin:arm64|Darwin:aarch64) ;;
            *) echo 'unsupported grouped engine runner system' >&2; exit 1 ;;
          esac
          engine_path=$(env -u GH_TOKEN -u GITHUB_TOKEN -u GITHUB_OAUTH_TOKEN -u ATTIC_TOKEN -u CACHIX_AUTH_TOKEN -u CACHIX_SIGNING_KEY nix build --no-link --no-update-lock-file --print-out-paths --option accept-flake-config false --option access-tokens '' --option substituters https://cache.nixos.org "github:caniko/simit/$SIMIT_CI_ENGINE_REVISION#default")
          [[ "$engine_path" =~ ^/nix/store/[0-9a-z]{32}-[A-Za-z0-9+._?=-]+$ ]] || { echo 'Invalid engine output inventory' >&2; exit 1; }
          test -x "$engine_path/bin/simit"
          "$engine_path/bin/simit" ci nix-group --help > /dev/null
          printf '%s\n' "$SIMIT_CI_ENGINE_REVISION" > "$SIMIT_NIX_BUILD_RESULTS/engine-source-revision"
          engine_digest=$(nix hash file --type sha256 --base16 "$engine_path/bin/simit")
          printf '%s  %s\n' "$engine_digest" "$engine_path/bin/simit" > "$SIMIT_NIX_BUILD_RESULTS/engine-executable.sha256"
          printf '%s\n' "SIMIT_CI_ENGINE=$engine_path/bin/simit" >> "$GITHUB_ENV"
"#);
    let cache_guard = if k8s.is_some() {
        super::k8s_profile::TRUSTED_CACHE_GUARD
    } else {
        ""
    };
    push_engine_cache_save(&mut workflow, &revision, cache_guard);
    push_required_env_step_with_context(&mut workflow, &options.required_secrets, |w| {
        push_producer_env(w, producer_options);
    });
    if options.kvm || any_k8s_kvm_group {
        if job_k8s.is_some() {
            push_k8s_kvm_steps(&mut workflow, native_runners, true);
        } else {
            push_hosted_kvm_step(&mut workflow, native_runners);
        }
    }
    if job_k8s.is_some() {
        push_k8s_extra_setup_steps_with_context(&mut workflow, extra_setup, |w| {
            push_producer_env(w, producer_options);
        });
        push_k8s_extra_setup_steps_with_context(&mut workflow, &options.extra_setup, |w| {
            push_producer_env(w, producer_options);
        });
    } else {
        push_extra_setup_steps_with_context(&mut workflow, extra_setup, |w| {
            push_producer_env(w, producer_options);
        });
        push_extra_setup_steps_with_context(&mut workflow, &options.extra_setup, |w| {
            push_producer_env(w, producer_options);
        });
    }
    push_required_env_step_with_context(&mut workflow, &options.required_env, |w| {
        push_producer_env(w, producer_options);
    });
    nix_dependencies::import(&mut workflow, runner, producer_options, installables)?;
    push_input_cache_restore(&mut workflow, producer_options);
    let mut limits = Vec::new();
    if let Some(value) = options.max_jobs {
        limits.extend(["--max-jobs".to_owned(), value.to_string()]);
    }
    if let Some(value) = options.cores {
        limits.extend(["--cores".to_owned(), value.to_string()]);
    }
    workflow.push_str("      - name: Build Nix group\n        shell: bash\n        env:\n          SIMIT_NIX_GROUP: ${{ matrix.group }}\n");
    push_producer_env_lines(&mut workflow, producer_options);
    // use Bash's builtin printf, never argv/env. The full workflow has its own cap.
    workflow.push_str("        run: |\n          case \"$SIMIT_NIX_GROUP\" in\n");
    for (name, members) in &options.groups {
        let spec = crate::ci_runtime::group::GroupSpec {
            schema: "simit.nix-group-spec.v1".into(),
            members: members.clone(),
            plan: installables.to_vec(),
            check_systems: options.check_systems.clone(),
            limits: limits.clone(),
            post_build: options.post_build.clone(),
            post_build_always: options.post_build_always.clone(),
            fresh_installables: options.fresh_installables.clone(),
        };
        spec.validate()?;
        let quoted = shell_word(&serde_json::to_string(&spec)?);
        write!(
            workflow,
            "            {})\n              (umask 077; set -C; printf '%s' {quoted} > \"$SIMIT_NIX_BUILD_RESULTS/group-spec.json\")\n              ;;\n",
            shell_word(name)
        ).expect("write");
    }
    workflow.push_str("            *) echo 'Unknown Nix execution group' >&2; exit 1 ;;\n          esac\n          \"$SIMIT_CI_ENGINE\" ci nix-group --spec \"$SIMIT_NIX_BUILD_RESULTS/group-spec.json\"\n");
    if job_k8s.is_some() {
        let mut group_oci: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (name, members) in &options.groups {
            let oci_members: Vec<String> = members
                .iter()
                .filter(|inst| is_oci_installable(inst, &options.oci_installables))
                .cloned()
                .collect();
            if !oci_members.is_empty() {
                group_oci.insert(name.clone(), oci_members);
            }
        }
        push_daemonless_oci_steps_for_groups(
            &mut workflow,
            &group_oci,
            options.oci_publish_registry.as_deref(),
        );
        push_quarantined_nar_output_step(
            &mut workflow,
            "nix-group-${{ strategy.job-index }}",
            true,
        );
    }
    push_input_cache_save(&mut workflow, producer_options, cache_guard);
    push_diagnostics_fallback(&mut workflow, producer_options);
    write!(
        workflow,
        "      - name: Upload Nix build evidence\n        if: {}\n",
        StepCondition::Always.expression()
    )
    .expect("write");
    push_action_uses(
        &mut workflow,
        Platform::Github,
        None,
        "upload-artifact",
        nix_build_action_version(runner, options, "v7.0.2", "v4.6.2"),
        "v4.6.2",
    );
    write!(
        workflow,
        "\n        with:\n          name: nix-build-${{{{ strategy.job-index }}}}\n          retention-days: {}\n          if-no-files-found: error\n          path: |\n            ${{{{ runner.temp }}}}/simit-nix-build-${{{{ strategy.job-index }}}}\n",
        options.artifact_retention_days.unwrap_or(14)
    ).expect("write");
    for path in &options.artifact_paths {
        writeln!(workflow, "            {path}").expect("write");
    }
    nix_dependencies::job(
        &mut workflow,
        runner,
        extra_setup,
        substituters,
        trusted_public_keys,
        options,
        installables,
        nix_setup,
        k8s,
    )?;
    push_docs_gate_job(
        &mut workflow,
        Platform::Github,
        nix_build_action_version(runner, options, CHECKOUT_VERSION, CHECKOUT_COMPAT_VERSION),
        None,
    );
    // Include every group spec, repeated fallback hook, YAML escape and transport
    // step in GitHub's decimal 500 KB workflow-file budget before any writes.
    ensure!(
        workflow.len() <= 500_000,
        "grouped Nix build exceeds GitHub's 500000-byte workflow limit (rendered {} bytes)",
        workflow.len()
    );
    if let Some(k8s) = k8s {
        validate_qualification_workflow_security(&workflow, k8s.allow_public_k8s_pool)?;
    }
    Ok(GeneratedFile {
        relative_path: PathBuf::from(".github/workflows/nix-builds.yaml"),
        content: workflow,
    })
}

/// GitHub keeps a 10 GB repository cache; one input closure must not evict the rest.
// ponytail: fixed 4 GiB per-input ceiling; make it configurable if a real input needs more.
const INPUT_CACHE_MAX_KIB: u64 = 4 << 20;

fn engine_cache_key(revision: &str) -> String {
    format!("simit-engine-v2-${{{{ {revision} }}}}-${{{{ runner.os }}}}-${{{{ runner.arch }}}}")
}

/// Reuse the pinned engine's closure across runs instead of compiling it in
/// every group job. Provisioning still evaluates the same pin and records its
/// digest; a miss or unreadable entry is an ordinary build. Like cached inputs,
/// entries carry the trust of the repository's default-branch runs.
///
/// The restore, import and export steps always run and decide inside their
/// scripts, so their outcome needs no proof: without an enrolled revision the
/// restore misses and provisioning fails as before. Only the save, an action
/// that cannot be guarded by a script, stays conditional (an optional step).
fn push_engine_cache_restore(workflow: &mut String, revision: &str) {
    write!(
        workflow,
        "      - name: Restore grouped-build engine\n        id: simit-engine-cache\n        uses: {}\n        with:\n          path: ${{{{ runner.temp }}}}/simit-engine-cache\n          key: {}\n",
        cache_action("restore"),
        engine_cache_key(revision)
    ).expect("write");
    workflow.push_str(r#"      - name: Import grouped-build engine
        shell: bash
        env:
          SIMIT_ENGINE_CACHE_HIT: ${{ steps.simit-engine-cache.outputs.cache-hit }}
          BASH_ENV: ''
          ENV: ''
          NIX_CONFIG: 'experimental-features = nix-command flakes'
          NIX_USER_CONF_FILES: /dev/null
          NIX_PATH: ''
        run: |
          set -euo pipefail
          [ "$SIMIT_ENGINE_CACHE_HIT" = true ] || exit 0
          cache_root="$RUNNER_TEMP/simit-engine-cache"
          # Copy from the recorded root: `--all` lists a file cache under placeholder
          # names, so the daemon rejects paths whose references are not yet valid.
          root=$(cat "$cache_root/root" 2>/dev/null || true)
          if [[ "$root" =~ ^/nix/store/[0-9a-z]{32}-[A-Za-z0-9+._?=-]+$ ]]; then
            env -u GH_TOKEN -u GITHUB_TOKEN -u GITHUB_OAUTH_TOKEN -u ATTIC_TOKEN -u CACHIX_AUTH_TOKEN -u CACHIX_SIGNING_KEY nix copy --no-check-sigs --from "file://$cache_root" "$root" || echo '::warning::Cached grouped-build engine failed to import; building it normally'
          else
            echo '::warning::Cached grouped-build engine has no valid root; building it normally'
          fi
          rm -rf "$cache_root"
"#);
}

fn push_engine_cache_save(workflow: &mut String, revision: &str, guard: &str) {
    workflow.push_str(r#"      - name: Export grouped-build engine
        id: simit-engine-cache-save
        shell: bash
        env:
          SIMIT_ENGINE_CACHE_HIT: ${{ steps.simit-engine-cache.outputs.cache-hit }}
          BASH_ENV: ''
          ENV: ''
          NIX_CONFIG: 'experimental-features = nix-command flakes'
          NIX_USER_CONF_FILES: /dev/null
          NIX_PATH: ''
        run: |
          set -euo pipefail
          [ "$SIMIT_ENGINE_CACHE_HIT" != true ] || exit 0
          cache_root="$RUNNER_TEMP/simit-engine-cache"
          rm -rf "$cache_root"
          if nix copy --to "file://$cache_root?compression=zstd" "${SIMIT_CI_ENGINE%/bin/simit}"; then
            printf '%s\n' "${SIMIT_CI_ENGINE%/bin/simit}" > "$cache_root/root"
            printf 'save=true\n' >> "$GITHUB_OUTPUT"
          else
            echo '::warning::Grouped-build engine failed to export; not saving it'
          fi
"#);
    write!(
        workflow,
        "      - name: Save grouped-build engine\n        if: ${{{{ {guard}steps.simit-engine-cache-save.outputs.save == 'true' }}}}\n        uses: {}\n        with:\n          path: ${{{{ runner.temp }}}}/simit-engine-cache\n          key: {}\n",
        cache_action("save"),
        engine_cache_key(revision)
    ).expect("write");
}

fn push_input_cache_hits(workflow: &mut String, options: &NixBuildConfig) {
    for index in 0..options.cache_installables.len() {
        writeln!(
            workflow,
            "          SIMIT_NIX_CACHE_HIT_{index}: ${{{{ steps.simit-nix-cache-{index}.outputs.cache-hit }}}}"
        ).expect("write");
    }
}

/// Cross-run reuse of declared heavy inputs, keyed by their exact derivation.
/// A miss or unreadable entry is an ordinary build; a cached closure can never
/// satisfy a qualification output of the job.
fn push_input_cache_restore(workflow: &mut String, options: &NixBuildConfig) {
    if options.cache_installables.is_empty() {
        return;
    }
    workflow.push_str("      - name: Resolve cached Nix inputs\n        id: simit-nix-cache\n        shell: bash\n");
    push_producer_env(workflow, options);
    workflow.push_str(r#"        run: |
          set -euo pipefail
          cache_root="$RUNNER_TEMP/simit-nix-cache"
          mkdir -p "$cache_root"
          resolve() {
            local drv
            drv=$(nix path-info --derivation --no-update-lock-file "$2")
            [[ "$drv" =~ ^/nix/store/([0-9a-z]{32})-[^/]+\.drv$ ]] || { echo "Cached Nix input $2 must select exactly one local derivation" >&2; exit 1; }
            printf '%s\n' "$drv" > "$cache_root/$1.drv"
            printf 'key-%s=simit-nix-input-v1-%s\n' "$1" "${BASH_REMATCH[1]}" >> "$GITHUB_OUTPUT"
          }
"#);
    for (index, installable) in options.cache_installables.iter().enumerate() {
        writeln!(
            workflow,
            "          resolve {index} {}",
            shell_word(installable)
        )
        .expect("write");
    }
    for index in 0..options.cache_installables.len() {
        write!(
            workflow,
            "      - name: Restore cached Nix input {index}\n        id: simit-nix-cache-{index}\n        uses: {}\n        with:\n          path: ${{{{ runner.temp }}}}/simit-nix-cache/{index}\n          key: ${{{{ steps.simit-nix-cache.outputs.key-{index} }}}}\n",
            cache_action("restore")
        ).expect("write");
    }
    workflow.push_str("      - name: Import cached Nix inputs\n        shell: bash\n        env:\n          SIMIT_NIX_GROUP: ${{ matrix.group }}\n");
    push_input_cache_hits(workflow, options);
    push_producer_env_lines(workflow, options);
    workflow.push_str("        run: |\n          set -euo pipefail\n          cache_root=\"$RUNNER_TEMP/simit-nix-cache\"\n          case \"$SIMIT_NIX_GROUP\" in\n");
    for (name, members) in &options.groups {
        let attrs: Vec<_> = members
            .iter()
            .map(|member| shell_word(member.split_once('^').map_or(member, |(path, _)| path)))
            .collect();
        writeln!(
            workflow,
            "            {}) members=({}) ;;",
            shell_word(name),
            attrs.join(" ")
        )
        .expect("write");
    }
    workflow.push_str(r#"            *) echo 'Unknown Nix execution group' >&2; exit 1 ;;
          esac
          gate_drvs=$(nix path-info --derivation --no-update-lock-file "${members[@]}")
          gates=$(nix-store --query --outputs $gate_drvs)
          test -n "$gates"
          import_input() {
            local hit="SIMIT_NIX_CACHE_HIT_$1" outputs closure
            [ "${!hit}" = true ] || return 0
            outputs=$(nix-store --query --outputs "$(cat "$cache_root/$1.drv")")
            if ! closure=$(nix path-info --store "file://$cache_root/$1" --recursive $outputs); then
              echo "::warning::Cached Nix input $1 is unreadable; building it normally"
              rm -rf "$cache_root/$1"
              return 0
            fi
            if grep -xF -- "$gates" <<< "$closure"; then
              echo "Cached Nix input $1 contains the qualification outputs above" >&2
              exit 1
            fi
            nix copy --no-check-sigs --from "file://$cache_root/$1" $outputs || echo "::warning::Cached Nix input $1 failed to import; building it normally"
            rm -rf "$cache_root/$1"
          }
"#);
    for index in 0..options.cache_installables.len() {
        writeln!(workflow, "          import_input {index}").expect("write");
    }
}

/// Publish only inputs this job realized, including when a later gate failed.
fn push_input_cache_save(workflow: &mut String, options: &NixBuildConfig, guard: &str) {
    if options.cache_installables.is_empty() {
        return;
    }
    write!(
        workflow,
        "      - name: Export cached Nix inputs\n        id: simit-nix-cache-save\n        if: {}\n        shell: bash\n        env:\n",
        StepCondition::NotCancelled.wrapped()
    ).expect("write");
    push_input_cache_hits(workflow, options);
    push_producer_env_lines(workflow, options);
    workflow.push_str(&r#"        run: |
          set -euo pipefail
          cache_root="$RUNNER_TEMP/simit-nix-cache"
          export_input() {
            local hit="SIMIT_NIX_CACHE_HIT_$1" outputs kib
            [ "${!hit}" != true ] && test -s "$cache_root/$1.drv" || return 0
            outputs=$(nix-store --query --outputs "$(cat "$cache_root/$1.drv")")
            nix-store --check-validity $outputs 2>/dev/null || return 0
            if ! nix copy --to "file://$cache_root/$1?compression=zstd" $outputs; then
              echo "::warning::Cached Nix input $1 failed to export; not saving it"
              rm -rf "$cache_root/$1"
              return 0
            fi
            # POSIX du: Darwin has no byte-granular -b.
            kib=$(du -sk "$cache_root/$1" | cut -f1)
            if [ "$kib" -gt MAX_KIB ]; then
              echo "::warning::Cached Nix input $1 closure is $kib KiB; not saving above MAX_KIB KiB"
              rm -rf "$cache_root/$1"
              return 0
            fi
            printf 'save-%s=true\n' "$1" >> "$GITHUB_OUTPUT"
          }
"#.replace("MAX_KIB", &INPUT_CACHE_MAX_KIB.to_string()));
    for index in 0..options.cache_installables.len() {
        writeln!(workflow, "          export_input {index}").expect("write");
    }
    for index in 0..options.cache_installables.len() {
        write!(
            workflow,
            "      - name: Save cached Nix input {index}\n        if: ${{{{ !cancelled() && {guard}steps.simit-nix-cache-save.outputs.save-{index} == 'true' }}}}\n        uses: {}\n        with:\n          path: ${{{{ runner.temp }}}}/simit-nix-cache/{index}\n          key: ${{{{ steps.simit-nix-cache.outputs.key-{index} }}}}\n",
            cache_action("save")
        ).expect("write");
    }
}

fn push_diagnostics_fallback(workflow: &mut String, options: &NixBuildConfig) {
    if options.post_build_always.is_empty() {
        return;
    }
    // The collectors must survive failed engine provisioning or admission.
    // Render static member arms so the fallback needs only the job's shell.
    write!(
        workflow,
        "      - name: Retain uncollected group diagnostics\n        if: {}\n",
        StepCondition::NotCancelled.wrapped()
    )
    .expect("write");
    workflow.push_str("        env:\n          SIMIT_NIX_GROUP: ${{ matrix.group }}\n          SIMIT_NIX_BUILD_RESULTS: ${{ runner.temp }}/simit-nix-build-${{ strategy.job-index }}\n");
    push_producer_env_lines(workflow, options);
    workflow.push_str("        run: |\n          group_root=\"$SIMIT_NIX_BUILD_RESULTS\"\n          collector_failed=0\n          case \"$SIMIT_NIX_GROUP\" in\n");
    for (name, members) in &options.groups {
        writeln!(workflow, "            {})", shell_word(name)).expect("write");
        for (index, installable) in members.iter().enumerate() {
            write!(
                workflow,
                "              export INSTALLABLE={}\n              export SIMIT_NIX_BUILD_RESULTS=\"$group_root/{index}\"\n              mkdir -p \"$SIMIT_NIX_BUILD_RESULTS\"\n              if [ ! -e \"$SIMIT_NIX_BUILD_RESULTS/diagnostics-complete\" ]; then\n",
                shell_word(installable)
            ).expect("write");
            for (hook, script) in options.post_build_always.iter().enumerate() {
                let quoted = shell_word(script).replace('\n', "\n          ");
                let wrapper = shell_word(crate::ci_runtime::group::HOOK_FILE_COMMAND)
                    .replace('\n', "\n          ");
                write!(
                    workflow,
                    "                (umask 077; set -C; printf '%s' {quoted} > \"$SIMIT_NIX_BUILD_RESULTS/fallback-diagnostic-{hook}.script\")\n                status=0\n                SIMIT_NIX_HOOK_FILE=\"$SIMIT_NIX_BUILD_RESULTS/fallback-diagnostic-{hook}.script\" bash -e -o pipefail -c {wrapper} || status=$?\n                printf '%s\\n' \"$status\" > \"$SIMIT_NIX_BUILD_RESULTS/fallback-diagnostic-{hook}.status\"\n                if [ \"$status\" -ne 0 ]; then collector_failed=1; fi\n"
                ).expect("write");
            }
            workflow.push_str("                printf 'completed\\n' > \"$SIMIT_NIX_BUILD_RESULTS/diagnostics-complete\"\n              fi\n");
        }
        workflow.push_str("              ;;\n");
    }
    workflow.push_str("            *) echo 'Unknown Nix diagnostic group' >&2; exit 1 ;;\n          esac\n          exit \"$collector_failed\"\n");
}

fn push_producer_env(workflow: &mut String, options: &NixBuildConfig) {
    if !options.extra_env.is_empty() {
        workflow.push_str("        env:\n");
        push_producer_env_lines(workflow, options);
    }
}

pub(super) fn push_producer_env_lines(workflow: &mut String, options: &NixBuildConfig) {
    for (name, value) in &options.extra_env {
        writeln!(
            workflow,
            "          {name}: \"{}\"",
            yaml_double_quote(value)
        )
        .expect("write");
    }
}
