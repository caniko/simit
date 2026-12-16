//! Independent publisher execution. Candidate Cargo configuration, wrappers,
//! hooks and build scripts are never run with the publishing credential.

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::io::Read;
use std::path::Path;
use std::process::{Command, Output};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use base64::Engine;
use reqwest::blocking::Client;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tempfile::TempDir;

use super::archive::{
    CrateMember, MAX_CRATE_BYTES, crate_from_provider_zip, crate_members, ensure_crates_io_size,
    verify_reconstructed_crate,
};
use super::source::Submodules;
use super::{
    CompletedRunEvent, PublisherContext, PublisherPolicy, ReleaseArtifact, ReleaseRun,
    bind_independent_release_push, bind_native_release_push, bind_prefixed_release_push,
    verify_release_artifact_archive,
};
use crate::cli::{PublisherStage, ReleaseCommand};
use crate::release_identity::TagPrefix;

mod release_plz;
#[cfg(test)]
mod submodule_tests;

const MAX_PROVIDER_BYTES: u64 = 160 * 1024 * 1024;

fn env_value(name: &str) -> Result<String> {
    env::var(name).with_context(|| format!("trusted publisher requires {name}"))
}

fn package_name(name: &str) -> Result<()> {
    ensure!(
        !name.is_empty()
            && name.len() <= 64
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte)),
        "invalid publisher package name"
    );
    Ok(())
}

pub(super) fn data_command(program: &str, state: &Path) -> Result<Command> {
    let mut command = Command::new(program);
    command
        .env_clear()
        .current_dir(state)
        .env("PATH", env_value("PATH")?)
        .env("HOME", state.join("home"))
        .env("CARGO_HOME", state.join("cargo-home"))
        .env("CARGO_TARGET_DIR", state.join("target"))
        .env(
            "RUSTUP_HOME",
            env::var_os("RUSTUP_HOME").map_or(
                std::path::PathBuf::from(env_value("HOME")?).join(".rustup"),
                std::path::PathBuf::from,
            ),
        )
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        // Recreate only the fixed trusted transport policy. Never inherit
        // candidate/global Git config, SSH agents or provider credentials.
        .env("GIT_CONFIG_COUNT", "2")
        .env("GIT_CONFIG_KEY_0", "url.https://github.com/.insteadOf")
        .env("GIT_CONFIG_VALUE_0", "ssh://git@github.com/")
        .env("GIT_CONFIG_KEY_1", "url.https://github.com/.insteadOf")
        .env("GIT_CONFIG_VALUE_1", "git@github.com:")
        .env("CARGO_NET_GIT_FETCH_WITH_CLI", "true")
        .env("GNUPGHOME", state.join("gpg"));
    Ok(command)
}

pub(super) fn output(command: &mut Command) -> Result<Output> {
    let output = command
        .output()
        .context("execute trusted data-only release tool")?;
    // Do not echo arguments, HTTP headers, candidate output or credentials.
    ensure!(
        output.status.success(),
        "trusted release data tool failed ({})",
        output.status
    );
    Ok(output)
}

fn api_json(client: &Client, token: &str, path: &str) -> Result<Value> {
    let response = client
        .get(format!("https://api.github.com/{path}"))
        .bearer_auth(token)
        .send()?
        .error_for_status()?;
    let mut bytes = Vec::new();
    response.take(4 * 1024 * 1024 + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() <= 4 * 1024 * 1024,
        "provider JSON exceeds byte limit"
    );
    Ok(serde_json::from_slice(&bytes)?)
}

pub fn run(command: ReleaseCommand) -> Result<()> {
    ensure!(
        !command.dry_run,
        "--dry-run is not supported for the trusted publisher; use --publisher-stage prepare for credential-free verification"
    );
    if command.release_plz_archives.is_some() {
        ensure!(
            !command.source_submodules && command.cargo_manifest.is_none(),
            "release-plz publication does not admit submodules or component workspaces"
        );
        return release_plz::run(command);
    }
    let publisher_stage = command
        .publisher_stage
        .context("--publisher-stage is required")?;
    ensure!(
        command.packages.len() == 1 && !command.workspace,
        "trusted publication selects exactly one --package"
    );
    let name = &command.packages[0];
    let native = command.native_manifest.is_some();
    // A signed-source-relative component workspace manifest, never an escape.
    let cargo_manifest = command.cargo_manifest.as_ref().map_or_else(
        || "Cargo.toml".into(),
        |path| path.as_std_path().to_path_buf(),
    );
    ensure!(
        (!native || command.cargo_manifest.is_none())
            && cargo_manifest.file_name() == Some("Cargo.toml".as_ref())
            && cargo_manifest
                .components()
                .all(|part| matches!(part, std::path::Component::Normal(_))),
        "--cargo-manifest must be a relative Cargo.toml inside the signed source"
    );
    if !native {
        package_name(name)?;
    }
    let namespace = command.tag_namespace.as_deref();
    ensure!(
        native || namespace.is_none_or(|package| package == name),
        "publisher tag namespace must equal the selected crate"
    );
    let reconstruction = if command.reconstruct_packages.is_empty() {
        vec![name.clone()]
    } else {
        command.reconstruct_packages.clone()
    };
    ensure!(
        reconstruction.contains(name),
        "selected publisher crate is absent from reconstruction set"
    );
    if !native {
        for package in &reconstruction {
            package_name(package)?;
        }
    }
    let repository = env_value("GITHUB_REPOSITORY")?;
    ensure!(
        command.secrets_repo.as_deref() == Some(repository.as_str()),
        "publisher --repo differs from native repository context"
    );
    let event: CompletedRunEvent =
        serde_json::from_slice(&fs::read(env_value("GITHUB_EVENT_PATH")?)?)?;
    let source_workflow = command
        .source_workflow
        .clone()
        .context("--source-workflow is required")?;
    let publisher_workflow = command
        .publisher_workflow
        .clone()
        .context("--publisher-workflow is required")?;
    let context = PublisherContext {
        event_name: env_value("GITHUB_EVENT_NAME")?,
        workflow_ref: env_value("GITHUB_WORKFLOW_REF")?,
        workflow_sha: env_value("GITHUB_WORKFLOW_SHA")?,
        git_ref: env_value("GITHUB_REF")?,
    };
    let token = env_value("GITHUB_TOKEN")?;
    // Fixed provider/registry hosts; no candidate-selected endpoint or redirect auth.
    let client = Client::builder()
        .user_agent("simit-trusted-publisher")
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(60))
        .build()?;
    let native_repository = api_json(&client, &token, &format!("repos/{repository}"))?;
    let default_branch = native_repository["default_branch"]
        .as_str()
        .context("provider repository has no default branch")?
        .to_owned();
    ensure!(
        native_repository["id"].as_u64() == Some(event.repository.id),
        "provider repository identity differs from completion event"
    );
    let workflow_name = source_workflow
        .strip_prefix(".github/workflows/")
        .context("invalid source workflow path")?;
    ensure!(
        !workflow_name.contains(['/', '\\', '@']),
        "invalid source workflow filename"
    );
    let workflow = api_json(
        &client,
        &token,
        &format!("repos/{repository}/actions/workflows/{workflow_name}"),
    )?;
    ensure!(
        workflow["path"].as_str() == Some(source_workflow.as_str()),
        "native source workflow path differs from trusted policy"
    );
    let policy = PublisherPolicy {
        repository: repository.clone(),
        default_branch,
        source_workflow_path: source_workflow,
        source_workflow_id: workflow["id"].as_u64().context("missing workflow ID")?,
        publisher_workflow_path: publisher_workflow,
    };
    let provider: ReleaseRun = serde_json::from_value(api_json(
        &client,
        &token,
        &format!("repos/{repository}/actions/runs/{}", event.workflow_run.id),
    )?)?;
    let tag_prefix = if command.publisher_tag_prefix == "v" {
        TagPrefix::V
    } else {
        TagPrefix::None
    };
    let bound = if native {
        bind_native_release_push(
            &policy,
            &context,
            &event,
            &provider,
            namespace.context("native publisher requires namespace")?,
        )?
    } else if let Some(package) = namespace {
        bind_independent_release_push(&policy, &context, &event, &provider, package)?
    } else {
        bind_prefixed_release_push(&policy, &context, &event, &provider, tag_prefix)?
    };
    let state = TempDir::new()?;
    for directory in ["home", "cargo-home", "gpg"] {
        fs::create_dir(state.path().join(directory))?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(state.path().join("gpg"), fs::Permissions::from_mode(0o700))?;
    }
    let trusted_root = env::current_dir()?;
    let trusted_head = output(
        data_command("git", state.path())?
            .arg("-C")
            .arg(&trusted_root)
            .args(["rev-parse", "HEAD"]),
    )?;
    ensure!(
        String::from_utf8(trusted_head.stdout)?.trim() == context.workflow_sha,
        "publisher checkout is not the independent workflow SHA"
    );
    // The key is read only from the admitted default-branch checkout.
    let key = trusted_root.join("keys/maintainers.gpg");
    ensure!(
        fs::symlink_metadata(&key)?.file_type().is_file(),
        "trusted keyring must be a regular file"
    );
    output(
        data_command("gpg", state.path())?
            .args(["--batch", "--import"])
            .arg(key),
    )?;
    let source = state.path().join("source");
    output(data_command("git", state.path())?.arg("init").arg(&source))?;
    output(
        data_command("git", state.path())?
            .arg("-C")
            .arg(&source)
            .args(["remote", "add", "origin"])
            .arg(format!("https://github.com/{repository}.git")),
    )?;
    let fetch = || -> Result<Command> {
        let mut fetch = data_command("git", state.path())?;
        // Read-only Actions authentication; never forward a crates.io token to Git.
        fetch
            .env("GIT_CONFIG_COUNT", "3")
            .env("GIT_CONFIG_KEY_2", "http.https://github.com/.extraheader")
            .env(
                "GIT_CONFIG_VALUE_2",
                format!(
                    "Authorization: Basic {}",
                    base64::engine::general_purpose::STANDARD
                        .encode(format!("x-access-token:{token}"))
                ),
            );
        Ok(fetch)
    };
    output(
        fetch()?
            .arg("-C")
            .arg(&source)
            .args(["fetch", "--no-tags", "origin"])
            .arg(format!(
                "refs/tags/{}:refs/tags/{}",
                bound.source_head_label, bound.source_head_label
            )),
    )?;
    // A semver branch label alone is insufficient: require the independently
    // trusted maintainer signature and exact original-run commit before reading source.
    verify_signed_tag_identity(
        state.path(),
        &source,
        &bound.source_head_label,
        &bound.source_sha,
    )?;
    // The tag proves authorship, not integration. The enrolled build workflow
    // and its tags live on arbitrary commits, while the environment's branch
    // restriction only constrains the downstream workflow_run ref. Fetch the
    // repository's default branch from the provider and require the signed
    // source commit to be reachable from it before admitting any source data.
    verify_source_reachable_from_default_branch(
        state.path(),
        &source,
        &policy.default_branch,
        &bound.source_sha,
        &fetch,
    )?;
    let signed_workflow = output(
        data_command("git", state.path())?
            .arg("-C")
            .arg(&source)
            .args(["show"])
            .arg(format!(
                "{}:{}",
                bound.source_sha, policy.source_workflow_path
            )),
    )?;
    let enrolled_workflow = fs::read(trusted_root.join(&policy.source_workflow_path))?;
    let native_upload_name = if native {
        Some(verify_native_builder(
            &enrolled_workflow,
            namespace.context("native publisher requires namespace")?,
        )?)
    } else {
        None
    };
    if namespace.is_some() || tag_prefix == TagPrefix::V {
        verify_tag_only_source_workflow_with_prefix(
            &signed_workflow.stdout,
            &enrolled_workflow,
            namespace,
            tag_prefix,
        )?;
    } else {
        verify_tag_only_source_workflow(&signed_workflow.stdout, &enrolled_workflow)?;
    }
    verify_referenced_reusable_workflows_from_git(
        state.path(),
        &source,
        &trusted_root,
        &bound.source_sha,
        &enrolled_workflow,
    )?;
    checkout_signed_source(state.path(), &source, &bound.source_sha)?;
    let submodules = if command.source_submodules {
        super::source::admit_submodules(
            &fetch,
            &source,
            &bound.source_sha,
            &super::source::github_owner_prefix(&repository)?,
        )?
    } else {
        Submodules::default()
    };
    let tracked = output(
        data_command("git", state.path())?
            .arg("-C")
            .arg(&source)
            .args(["ls-files", "--stage", "-z"]),
    )?;
    let mut inert_links =
        super::source::validate_signed_tree(&source, &tracked.stdout, &submodules.gitlinks)?;
    inert_links.extend(submodules.links);
    let artifact_prefix = if native {
        format!(
            "native-release-{}-",
            namespace.context("native publication requires --tag-namespace")?
        )
    } else {
        validate_workspace_manifest_paths(&source, &cargo_manifest, &inert_links)?;
        format!("simit-crate-{name}-")
    };
    let mut artifacts = Vec::new();
    for page in 1..=10 {
        let list = api_json(
            &client,
            &token,
            &format!(
                "repos/{repository}/actions/runs/{}/artifacts?per_page=100&page={page}",
                bound.source_run_id
            ),
        )?;
        let entries = list["artifacts"]
            .as_array()
            .context("missing native artifacts")?;
        for entry in entries {
            let artifact: ReleaseArtifact = serde_json::from_value(entry.clone())?;
            if !artifact.expired
                && artifact
                    .name
                    .strip_prefix(&artifact_prefix)
                    .and_then(|number| number.parse::<u64>().ok())
                    .is_some_and(|attempt| (1..=bound.source_run_attempt).contains(&attempt))
            {
                artifacts.push(artifact);
            }
        }
        if entries.len() < 100 {
            break;
        }
        ensure!(page < 10, "original run has too many artifacts");
    }
    // Native receipts cannot reconstruct built wheels/tarballs from source.
    // Only a successful hosted archive-builder attempt can supply reusable bytes.
    artifacts.sort_by_key(|artifact| artifact.id);
    let artifact = if native {
        select_native_artifact(
            &artifacts,
            &artifact_prefix,
            bound.source_run_attempt,
            |attempt, artifact| {
                let prior: ReleaseRun = serde_json::from_value(api_json(
                    &client,
                    &token,
                    &format!(
                        "repos/{repository}/actions/runs/{}/attempts/{attempt}",
                        bound.source_run_id
                    ),
                )?)?;
                let mut jobs = Vec::new();
                for page in 1..=10 {
                    let data = api_json(
                        &client,
                        &token,
                        &format!(
                            "repos/{repository}/actions/runs/{}/attempts/{attempt}/jobs?per_page=100&page={page}",
                            bound.source_run_id
                        ),
                    )?;
                    let entries = data["jobs"]
                        .as_array()
                        .context("missing original-attempt jobs")?;
                    jobs.extend(entries.iter().cloned());
                    if entries.len() < 100 {
                        break;
                    }
                    ensure!(page < 10, "original attempt has too many jobs");
                }
                if !native_attempt_succeeded(&provider, &prior, attempt, &jobs)? {
                    return Ok(false);
                }
                // Run success and an attempt-qualified name are insufficient:
                // another runner can delete/recreate an old artifact. GitHub's
                // original hosted upload step log independently binds ID/digest.
                let mut logs = Vec::new();
                client.get(format!("https://api.github.com/repos/{repository}/actions/runs/{}/attempts/{attempt}/logs", bound.source_run_id))
                    .bearer_auth(&token).send()?.error_for_status()?
                    .take(MAX_PROVIDER_BYTES + 1).read_to_end(&mut logs)?;
                ensure!(
                    logs.len() as u64 <= MAX_PROVIDER_BYTES,
                    "native attempt logs exceed byte limit"
                );
                let builder = jobs
                    .iter()
                    .find(|job| job["name"] == "validate")
                    .context("missing hosted native builder")?;
                native_upload_matches_artifact(
                    artifact,
                    builder,
                    &logs,
                    native_upload_name
                        .as_deref()
                        .context("missing enrolled native upload step")?,
                )
            },
        )?
    } else {
        artifacts
            .first()
            .context("original run has no live crate artifact")?
    };
    let selected_id = artifact.id;
    let selected_name = artifact.name.clone();
    let selected_digest = artifact.digest.clone();
    let artifact: ReleaseArtifact = serde_json::from_value(api_json(
        &client,
        &token,
        &format!("repos/{repository}/actions/artifacts/{}", artifact.id),
    )?)?;
    ensure!(
        artifact.id == selected_id
            && artifact.name == selected_name
            && artifact.digest == selected_digest
            && !artifact.expired,
        "refetched artifact differs from enrolled original-run identity"
    );
    let mut bytes = Vec::new();
    client
        .get(format!(
            "https://api.github.com/repos/{repository}/actions/artifacts/{}/zip",
            artifact.id
        ))
        .bearer_auth(&token)
        .send()?
        .error_for_status()?
        .take(MAX_PROVIDER_BYTES + 1)
        .read_to_end(&mut bytes)?;
    verify_release_artifact_archive(
        &bound,
        &artifact,
        &artifact.name,
        MAX_PROVIDER_BYTES,
        bytes.as_slice(),
    )?;
    if native {
        return super::native::run(
            &command,
            &bound,
            &source,
            &inert_links,
            &bytes,
            &artifact,
            state.path(),
        );
    }
    let root = format!("{name}-{}", bound.release_version);
    let candidate = crate_from_provider_zip(&bytes, &format!("{root}.crate"))?;
    // Cargo configuration is discovered from cwd, not --manifest-path. The cwd
    // and HOME/CARGO_HOME are fresh; env_clear removes wrappers, credential
    // providers, aliases, tokens and injected compiler flags. --no-verify never
    // compiles or runs a candidate build script. No Nix expression is evaluated.
    output(&mut reconstruction_command_for(
        state.path(),
        &source,
        &cargo_manifest,
        &reconstruction,
    )?)?;
    let reconstructed = fs::read(
        state
            .path()
            .join("target/package")
            .join(format!("{root}.crate")),
    )?;
    verify_reconstructed_crate(&candidate, &reconstructed, &root)?;
    let checksum = hex::encode(Sha256::digest(&candidate));
    let members = crate_members(&candidate, &root)?;
    super::source::reject_link_members(
        &members,
        &root,
        &source,
        &inert_links,
        &submodules.gitlinks,
    )?;
    let cargo_manifest = members
        .get(&format!("{root}/Cargo.toml"))
        .context("crate has no normalized manifest")?;
    let cargo_manifest: toml_edit::DocumentMut =
        std::str::from_utf8(&cargo_manifest.contents)?.parse()?;
    let metadata = upload_metadata(
        &cargo_manifest,
        &members,
        &root,
        name,
        &bound.release_version,
    )?;
    match publisher_stage {
        PublisherStage::Prepare => {
            ensure!(
                env::var_os("CRATES_IO_API_TOKEN").is_none(),
                "preparation must be credential-free"
            );
            let destination = command
                .publisher_output
                .context("prepare requires --publisher-output")?;
            let destination = destination.as_std_path();
            fs::create_dir(destination).context("publisher output must be a new directory")?;
            write_verified_source(destination, &root, &members)?;
            println!(
                "{}",
                serde_json::to_string(
                    &json!({"sourceRun": bound, "artifact": artifact.id, "checksum": checksum, "manifest": destination.join("Cargo.toml")})
                )?
            );
        }
        PublisherStage::Publish => {
            ensure!(
                command.publisher_output.is_none(),
                "publish does not accept a candidate working directory"
            );
            let publish_token = env::var("CRATES_IO_API_TOKEN").ok();
            publish_archive(
                &client,
                publish_token.as_deref(),
                &metadata,
                &candidate,
                &checksum,
            )?;
            wait_for_registry(
                &client,
                state.path(),
                name,
                &bound.release_version,
                &checksum,
            )?;
            println!(
                "{}",
                serde_json::to_string(
                    &json!({"sourceRun": bound, "artifact": artifact.id, "checksum": checksum, "published": true})
                )?
            );
        }
    }
    Ok(())
}

/// Materialize the dry-run source tree. Cargo reserves `Cargo.toml.orig` and
/// `.cargo_vcs_info.json` as package-generated names and rejects them in a
/// source tree with no `include` list, so they are omitted here. Both were
/// already compared against the signed source and bound to the archive checksum
/// before this point; `Cargo.toml` and `Cargo.lock` stay for `--locked`.
fn write_verified_source(
    destination: &Path,
    root: &str,
    members: &BTreeMap<String, CrateMember>,
) -> Result<()> {
    for (path, content) in members {
        let relative = path
            .strip_prefix(&format!("{root}/"))
            .context("invalid member root")?;
        if matches!(relative, "Cargo.toml.orig" | ".cargo_vcs_info.json") {
            continue;
        }
        let output = destination.join(relative);
        fs::create_dir_all(output.parent().context("member has no parent")?)?;
        write_verified_member(&output, content)?;
    }
    Ok(())
}

fn write_verified_member(output: &Path, member: &CrateMember) -> Result<()> {
    fs::write(output, &member.contents)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(output, fs::Permissions::from_mode(member.mode))?;
    }
    Ok(())
}

/// A maintainer signature authenticates a commit but does not integrate it.
/// The publisher therefore fetches the provider's default branch separately
/// (never the candidate checkout) and requires the signed commit to be an
/// ancestor. A failed fetch, a missing branch or an unmerged signed commit
/// aborts admission.
fn verify_source_reachable_from_default_branch(
    state: &Path,
    source: &Path,
    default_branch: &str,
    source_sha: &str,
    fetch: &dyn Fn() -> Result<Command>,
) -> Result<()> {
    ensure!(
        !default_branch.is_empty()
            && !default_branch.starts_with('-')
            && !default_branch
                .chars()
                .any(|character| character.is_control() || character.is_whitespace()),
        "invalid provider default branch"
    );
    ensure!(
        matches!(source_sha.len(), 40 | 64)
            && source_sha.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "invalid signed source revision"
    );
    let admitted = "refs/simit/default-branch";
    output(
        fetch()?
            .arg("-C")
            .arg(source)
            .args(["fetch", "--no-tags", "--force", "origin"])
            .arg(format!("refs/heads/{default_branch}:{admitted}")),
    )?;
    let status = data_command("git", state)?
        .arg("-C")
        .arg(source)
        .args(["merge-base", "--is-ancestor", source_sha, admitted])
        .status()
        .context("execute trusted source ancestry check")?;
    ensure!(
        status.success(),
        "signed source commit is not reachable from the default branch"
    );
    Ok(())
}

fn verify_signed_tag_identity(
    state: &Path,
    source: &Path,
    label: &str,
    expected_sha: &str,
) -> Result<()> {
    let reference = format!("refs/tags/{label}");
    output(
        data_command("git", state)?
            .arg("-C")
            .arg(source)
            .args(["verify-tag", &reference]),
    )?;
    let object = output(
        data_command("git", state)?
            .arg("-C")
            .arg(source)
            .args(["cat-file", "tag", &reference]),
    )?;
    let object = String::from_utf8(object.stdout)?;
    let header = object
        .split_once("\n\n")
        .context("signed tag has no header boundary")?
        .0;
    let names = header
        .lines()
        .filter_map(|line| line.strip_prefix("tag "))
        .collect::<Vec<_>>();
    ensure!(
        names == [label],
        "signed tag object name differs from provider release label"
    );
    let signed_sha = output(
        data_command("git", state)?
            .arg("-C")
            .arg(source)
            .args(["rev-parse", "--verify"])
            .arg(format!("{reference}^{{commit}}")),
    )?;
    ensure!(
        String::from_utf8(signed_sha.stdout)?.trim() == expected_sha,
        "signed tag differs from original run source"
    );
    Ok(())
}

fn checkout_signed_source(state: &Path, source: &Path, revision: &str) -> Result<()> {
    // Represent signed symlink blobs as inert target-text files. Cargo may not
    // consume them as manifests, declared inputs or archive members below.
    output(data_command("git", state)?.arg("-C").arg(source).args([
        "config",
        "core.symlinks",
        "false",
    ]))?;
    output(
        data_command("git", state)?
            .arg("-C")
            .arg(source)
            .args(["checkout", "--detach", revision]),
    )?;
    Ok(())
}

fn reconstruction_command(state: &Path, source: &Path, packages: &[String]) -> Result<Command> {
    reconstruction_command_for(state, source, Path::new("Cargo.toml"), packages)
}

/// `manifest` is the signed-source-relative Cargo workspace (or package) root.
fn reconstruction_command_for(
    state: &Path,
    source: &Path,
    manifest: &Path,
    packages: &[String],
) -> Result<Command> {
    ensure!(
        state.is_absolute() && source.is_absolute(),
        "reconstruction requires absolute isolated paths"
    );
    let mut cargo = data_command("cargo", state)?;
    // Cargo searches .cargo/config in cwd and every ancestor, even with an
    // explicit manifest path. A Nix /build ancestor can replace crates.io with
    // a vendor directory, hiding coordinated unpublished workspace packages.
    // Use a neutral filesystem-root cwd; all source/state paths stay explicit
    // and HOME/CARGO_HOME remain private. Candidate configuration stays unread.
    cargo.current_dir(
        state
            .ancestors()
            .last()
            .context("publisher state has no root")?,
    );
    cargo
        .args([
            "package",
            "--locked",
            "--no-verify",
            "--allow-dirty",
            "--registry",
            "crates-io",
            "--manifest-path",
        ])
        .arg(source.join(manifest));
    for package in packages {
        cargo.args(["--package", package]);
    }
    Ok(cargo)
}

fn string_array(item: Option<&toml_edit::Item>) -> Vec<String> {
    item.and_then(toml_edit::Item::as_array)
        .map(|array| {
            array
                .iter()
                .filter_map(|value| value.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

/// Native run head labels do not prove a tag push. The provider's exact push
/// source must contain the independently enrolled, exclusively tag-triggered
/// workflow definition. Binding only triggers would let the signed source add
/// credential authority, private runners or alternate jobs under those triggers.
fn verify_tag_only_source_workflow(signed: &[u8], enrolled: &[u8]) -> Result<()> {
    verify_tag_only_source_workflow_with_namespace(signed, enrolled, None)
}

fn verify_tag_only_source_workflow_with_namespace(
    signed: &[u8],
    enrolled: &[u8],
    namespace: Option<&str>,
) -> Result<()> {
    verify_tag_only_source_workflow_with_prefix(signed, enrolled, namespace, TagPrefix::default())
}

fn verify_tag_only_source_workflow_with_prefix(
    signed: &[u8],
    enrolled: &[u8],
    namespace: Option<&str>,
    prefix: TagPrefix,
) -> Result<()> {
    let tag_pattern = if let Some(package) = namespace {
        package_name(package)?;
        format!("{package}/v[0-9]*")
    } else {
        format!("{}[0-9]*", prefix.as_str())
    };
    let workflow: serde_yaml::Value = serde_yaml::from_slice(signed)?;
    let enrollment: serde_yaml::Value = serde_yaml::from_slice(enrolled)?;
    ensure!(
        workflow["on"] == enrollment["on"],
        "signed workflow trigger differs from independently enrolled tag-only trigger"
    );
    ensure!(
        workflow == enrollment,
        "signed workflow definition differs from independently enrolled credential-free workflow"
    );
    let triggers = workflow["on"]
        .as_mapping()
        .context("source workflow has no typed triggers")?;
    ensure!(
        triggers.len() == 1,
        "source publication must have only a tag-push trigger"
    );
    let push = triggers
        .get(serde_yaml::Value::String("push".into()))
        .and_then(serde_yaml::Value::as_mapping)
        .context("source workflow has no push trigger")?;
    ensure!(
        push.len() == 1
            && push
                .get(serde_yaml::Value::String("tags".into()))
                .and_then(serde_yaml::Value::as_sequence)
                .is_some_and(
                    |tags| tags.len() == 1 && tags[0].as_str() == Some(tag_pattern.as_str())
                ),
        "source publication must have only the enrolled semver tag filter"
    );
    Ok(())
}

const MAX_REUSABLE_WORKFLOW_DEPTH: usize = 4;

/// Any same-repo reusable workflow invoked by an enrolled release workflow
/// executes at the signed tag commit (`bound.source_sha`). Compare every
/// transitively referenced local `./.github/workflows/*.{yaml,yml}` callee at
/// `source_sha` against its independently enrolled definition on the trusted
/// default-branch checkout so an older signed revision with weaker
/// qualification cannot pass admission behind an unchanged compact caller.
fn verify_referenced_reusable_workflows_from_git(
    state: &Path,
    source: &Path,
    trusted_root: &Path,
    source_sha: &str,
    enrolled_root_workflow: &[u8],
) -> Result<()> {
    verify_referenced_reusable_workflows(enrolled_root_workflow, |rel_path| {
        let tree_entry = output(
            data_command("git", state)?
                .arg("-C")
                .arg(source)
                .args(["ls-tree", source_sha, "--", rel_path]),
        )
        .with_context(|| {
            format!("failed to inspect referenced reusable workflow `{rel_path}` at {source_sha}")
        })?;
        let entry_line = String::from_utf8_lossy(&tree_entry.stdout);
        ensure!(
            entry_line.starts_with("100644 blob ") || entry_line.starts_with("100755 blob "),
            "signed revision {source_sha} must contain regular file for referenced reusable workflow `{rel_path}`"
        );
        let signed = output(
            data_command("git", state)?
                .arg("-C")
                .arg(source)
                .args(["show"])
                .arg(format!("{source_sha}:{rel_path}")),
        )
        .with_context(|| {
            format!(
                "signed revision {source_sha} is missing referenced reusable workflow `{rel_path}`"
            )
        })?;
        let enrolled_path = trusted_root.join(rel_path);
        let metadata = fs::symlink_metadata(&enrolled_path).with_context(|| {
            format!("trusted checkout is missing referenced reusable workflow `{rel_path}`")
        })?;
        ensure!(
            metadata.file_type().is_file(),
            "trusted reusable workflow `{rel_path}` must be a regular file"
        );
        let enrolled = fs::read(&enrolled_path)
            .with_context(|| format!("failed to read trusted reusable workflow `{rel_path}`"))?;
        Ok((signed.stdout, enrolled))
    })
}

fn verify_referenced_reusable_workflows(
    enrolled_root_workflow: &[u8],
    mut load_pair: impl FnMut(&str) -> Result<(Vec<u8>, Vec<u8>)>,
) -> Result<()> {
    let root_doc: serde_yaml::Value = serde_yaml::from_slice(enrolled_root_workflow)?;
    let mut visited = std::collections::BTreeSet::new();
    let mut queue = std::collections::VecDeque::new();
    for rel_path in extract_local_reusable_workflows(&root_doc)? {
        if visited.insert(rel_path.clone()) {
            queue.push_back((rel_path, 1usize));
        }
    }
    while let Some((rel_path, depth)) = queue.pop_front() {
        ensure!(
            depth <= MAX_REUSABLE_WORKFLOW_DEPTH,
            "reusable workflow nesting exceeds GitHub Actions limit ({MAX_REUSABLE_WORKFLOW_DEPTH}) at `{rel_path}`"
        );
        let (signed_bytes, enrolled_bytes) = load_pair(&rel_path)?;
        let signed_doc: serde_yaml::Value = serde_yaml::from_slice(&signed_bytes)
            .with_context(|| format!("invalid YAML in signed reusable workflow `{rel_path}`"))?;
        let enrolled_doc: serde_yaml::Value = serde_yaml::from_slice(&enrolled_bytes)
            .with_context(|| format!("invalid YAML in enrolled reusable workflow `{rel_path}`"))?;
        ensure!(
            signed_doc == enrolled_doc,
            "signed reusable workflow `{rel_path}` differs from independently enrolled definition"
        );
        ensure!(
            has_workflow_call_trigger(&signed_doc["on"]),
            "referenced reusable workflow `{rel_path}` must declare a workflow_call trigger"
        );
        for nested in extract_local_reusable_workflows(&enrolled_doc)? {
            if visited.insert(nested.clone()) {
                queue.push_back((nested, depth + 1));
            }
        }
    }
    Ok(())
}

fn extract_local_reusable_workflows(workflow: &serde_yaml::Value) -> Result<Vec<String>> {
    let Some(jobs) = workflow.get("jobs").and_then(serde_yaml::Value::as_mapping) else {
        return Ok(Vec::new());
    };
    let uses_key = serde_yaml::Value::String("uses".into());
    let mut paths = Vec::new();
    for (job_name, job_def) in jobs {
        let Some(job_map) = job_def.as_mapping() else {
            continue;
        };
        let Some(uses_val) = job_map.get(&uses_key) else {
            continue;
        };
        let uses = uses_val.as_str().with_context(|| {
            format!(
                "reusable workflow reference in job `{}` must be a string",
                job_name.as_str().unwrap_or("<non-string>")
            )
        })?;
        if let Some(rel_path) = uses.strip_prefix("./") {
            ensure!(
                super::is_workflow_path(rel_path),
                "local reusable workflow reference `{uses}` must stay within .github/workflows/"
            );
            paths.push(rel_path.to_owned());
        }
    }
    Ok(paths)
}

fn has_workflow_call_trigger(on_value: &serde_yaml::Value) -> bool {
    match on_value {
        serde_yaml::Value::String(trigger) => trigger == "workflow_call",
        serde_yaml::Value::Sequence(triggers) => triggers
            .iter()
            .any(|item| item.as_str() == Some("workflow_call")),
        serde_yaml::Value::Mapping(triggers) => {
            triggers.contains_key(serde_yaml::Value::String("workflow_call".into()))
        }
        _ => false,
    }
}

fn select_native_artifact<'a>(
    artifacts: &'a [ReleaseArtifact],
    prefix: &str,
    max_attempt: u64,
    mut attempt_attested: impl FnMut(u64, &ReleaseArtifact) -> Result<bool>,
) -> Result<&'a ReleaseArtifact> {
    // Independently bind the selected ID and digest to the original successful
    // hosted upload, not a same-name replacement created by a later attempt.
    let mut selected: Option<&ReleaseArtifact> = None;
    let mut names = std::collections::BTreeSet::new();
    for artifact in artifacts {
        let Some(attempt) = artifact
            .name
            .strip_prefix(prefix)
            .and_then(|number| number.parse::<u64>().ok())
        else {
            continue;
        };
        if artifact.expired
            || !(1..=max_attempt).contains(&attempt)
            || artifact.name != format!("{prefix}{attempt}")
        {
            continue;
        }
        ensure!(
            names.insert(&artifact.name),
            "native artifact attempt has ambiguous provider archives"
        );
        let succeeded = attempt_attested(attempt, artifact)?;
        if succeeded && selected.is_none_or(|old| artifact.id < old.id) {
            selected = Some(artifact);
        }
    }
    selected.context("original run has no artifact from a successful hosted native builder attempt")
}

fn native_upload_matches_artifact(
    artifact: &ReleaseArtifact,
    builder: &Value,
    logs: &[u8],
    name: &str,
) -> Result<bool> {
    const MAX_LOG_BYTES: u64 = 4 * 1024 * 1024;
    let steps = builder["steps"]
        .as_array()
        .context("hosted builder has no step records")?;
    let uploads: Vec<_> = steps.iter().filter(|step| step["name"] == name).collect();
    ensure!(
        uploads.len() == 1,
        "hosted builder requires one native upload step record"
    );
    let upload = uploads[0];
    if upload["status"] != "completed" || upload["conclusion"] != "success" {
        return Ok(false);
    }
    let number = upload["number"]
        .as_u64()
        .filter(|number| *number > 0)
        .context("native upload step has no provider number")?;
    // GitHub's log ZIP separates steps. Qualification and packing output cannot
    // impersonate the trusted action by echoing its messages into another step.
    let filename = name.replace(['/', '\\', ':', '*', '?', '"', '<', '>', '|'], "_");
    let path = format!("validate/{number}_{filename}.txt");
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(logs))?;
    ensure!(
        archive.len() <= 10_000 && archive.file_names().filter(|name| *name == path).count() == 1,
        "original native upload log is missing or ambiguous"
    );
    let mut log = archive.by_name(&path)?;
    ensure!(
        log.size() <= MAX_LOG_BYTES,
        "native upload log exceeds byte limit"
    );
    let mut text = String::new();
    log.by_ref()
        .take(MAX_LOG_BYTES + 1)
        .read_to_string(&mut text)?;
    ensure!(
        text.len() as u64 <= MAX_LOG_BYTES,
        "native upload log exceeds byte limit"
    );
    let messages: Vec<_> = text
        .lines()
        .filter_map(|line| {
            let (timestamp, message) = line.split_once(' ')?;
            chrono::DateTime::parse_from_rfc3339(timestamp).ok()?;
            Some(message)
        })
        .collect();
    let digests: Vec<_> = messages
        .iter()
        .filter_map(|message| message.strip_prefix("SHA256 digest of uploaded artifact is "))
        .collect();
    let finalized = format!(
        "Artifact {} successfully finalized. Artifact ID ",
        artifact.name
    );
    let ids: Vec<_> = messages
        .iter()
        .filter_map(|message| message.strip_prefix(&finalized))
        .collect();
    ensure!(
        digests.len() == 1 && ids.len() == 1,
        "native upload log must bind a unique artifact ID and digest"
    );
    Ok(ids[0].parse::<u64>().ok() == Some(artifact.id)
        && artifact.digest.as_deref() == Some(format!("sha256:{}", digests[0]).as_str()))
}

fn native_attempt_succeeded(
    current: &ReleaseRun,
    prior: &ReleaseRun,
    attempt: u64,
    jobs: &[Value],
) -> Result<bool> {
    ensure!(
        prior.id == current.id
            && prior.run_attempt == attempt
            && attempt <= current.run_attempt
            && prior.workflow_id == current.workflow_id
            && prior.path == current.path
            && prior.event == "push"
            && prior.head_branch == current.head_branch
            && prior.head_sha == current.head_sha
            && prior.repository == current.repository
            && prior.head_repository == current.head_repository,
        "original native attempt identity differs from admitted source run"
    );
    if prior.status != "completed" || prior.conclusion.as_deref() != Some("success") {
        return Ok(false);
    }
    let builders: Vec<_> = jobs
        .iter()
        .filter(|job| job["name"] == "validate")
        .collect();
    ensure!(
        builders.len() == 1,
        "native attempt requires exactly one archive builder job"
    );
    let job = builders[0];
    Ok(job["run_id"].as_u64() == Some(prior.id)
        && job["run_attempt"].as_u64() == Some(attempt)
        && job["head_sha"].as_str() == Some(prior.head_sha.as_str())
        && job["status"] == "completed"
        && job["conclusion"] == "success"
        && job["runner_group_name"] == "GitHub Actions"
        && job["labels"] == json!(["ubuntu-24.04"]))
}

fn verify_native_builder(enrolled: &[u8], namespace: &str) -> Result<String> {
    let workflow: serde_yaml::Value = serde_yaml::from_slice(enrolled)?;
    ensure!(
        workflow["jobs"]["validate"]["runs-on"].as_str() == Some("ubuntu-24.04"),
        "native archives require the fixed hosted ubuntu-24.04 builder"
    );
    let expected_action = crate::render::ci::github_action_ref("actions/upload-artifact", "v7.0.2");
    let expected_action = expected_action
        .split(" #")
        .next()
        .unwrap_or(expected_action.as_str());
    let expected_name = format!("native-release-{namespace}-${{{{ github.run_attempt }}}}");
    let steps = workflow["jobs"]["validate"]["steps"]
        .as_sequence()
        .context("native builder has no upload steps")?;
    let uploads: Vec<_> = steps
        .iter()
        .filter(|step| step["with"]["name"].as_str() == Some(&expected_name))
        .collect();
    ensure!(
        uploads.len() == 1,
        "native builder must upload exactly one attempt-qualified immutable archive"
    );
    let upload = uploads[0];
    ensure!(
        upload["uses"].as_str() == Some(expected_action)
            && upload["if"].is_null()
            && (upload["continue-on-error"].is_null() || upload["continue-on-error"] == false)
            && (upload["with"]["overwrite"].is_null() || upload["with"]["overwrite"] == false),
        "native builder requires an unconditional immutable upload whose failure fails the job"
    );
    Ok(upload["name"]
        .as_str()
        .map_or_else(|| format!("Run {expected_action}"), str::to_owned))
}

fn manifest_string<'a>(table: &'a dyn toml_edit::TableLike, key: &str) -> Option<&'a str> {
    table.get(key).and_then(toml_edit::Item::as_str)
}

/// Cargo data-only packaging can read declared manifests, targets, readmes and
/// licenses. Keep all such reads inside the signed checkout before invoking it.
#[cfg(test)]
fn validate_manifest_paths(source: &Path) -> Result<()> {
    validate_manifest_paths_with_links(source, &std::collections::BTreeSet::new())
}

fn validate_manifest_paths_with_links(
    source: &Path,
    links: &std::collections::BTreeSet<std::path::PathBuf>,
) -> Result<()> {
    validate_workspace_manifest_paths(source, Path::new("Cargo.toml"), links)
}

fn validate_workspace_manifest_paths(
    source: &Path,
    manifest: &Path,
    links: &std::collections::BTreeSet<std::path::PathBuf>,
) -> Result<()> {
    fn path_is_inside(
        source: &Path,
        parent: &Path,
        value: &str,
        links: &std::collections::BTreeSet<std::path::PathBuf>,
    ) -> bool {
        let path = Path::new(value);
        if path.is_absolute() || value.contains('\\') {
            return false;
        }
        let mut resolved = parent.to_path_buf();
        for component in path.components() {
            match component {
                std::path::Component::Normal(part) => resolved.push(part),
                std::path::Component::CurDir => {}
                std::path::Component::ParentDir => {
                    resolved.pop();
                }
                _ => return false,
            }
            if !resolved.starts_with(source) {
                return false;
            }
        }
        resolved.starts_with(source) && !links.contains(&resolved)
    }
    fn inspect(
        source: &Path,
        parent: &Path,
        item: &toml_edit::Item,
        section: Option<&str>,
        links: &std::collections::BTreeSet<std::path::PathBuf>,
    ) -> Result<()> {
        if let Some(table) = item.as_table_like() {
            for (key, value) in table.iter() {
                // Cargo explicitly ignores free-form package/workspace
                // metadata. Dependency crates named metadata still retain
                // their real filesystem-path checks.
                if key == "metadata" && matches!(section, Some("package" | "workspace")) {
                    continue;
                }
                if ["path", "readme", "license-file", "build", "workspace"].contains(&key)
                    && let Some(path) = value.as_str()
                {
                    ensure!(
                        path_is_inside(source, parent, path, links),
                        "Cargo manifest path escapes signed source or depends on a Git symlink"
                    );
                }
                if key == "members" || key == "exclude" || key == "include" {
                    for path in string_array(Some(value)) {
                        let pattern = path.trim_start_matches('!');
                        // Cargo package include/exclude uses gitignore-style
                        // rooted patterns, not absolute filesystem paths.
                        let pattern = if section == Some("package")
                            && (key == "include" || key == "exclude")
                        {
                            pattern.strip_prefix('/').unwrap_or(pattern)
                        } else {
                            pattern
                        };
                        ensure!(
                            path_is_inside(source, parent, pattern, links),
                            "Cargo manifest pattern escapes signed source or depends on a Git symlink"
                        );
                    }
                }
                inspect(source, parent, value, Some(key), links)?;
            }
        }
        if let Some(tables) = item.as_array_of_tables() {
            for table in tables {
                inspect(
                    source,
                    parent,
                    &toml_edit::Item::Table(table.clone()),
                    section,
                    links,
                )?;
            }
        }
        Ok(())
    }
    fn dependency_manifests(
        table: &dyn toml_edit::TableLike,
        parent: &Path,
        pending: &mut Vec<std::path::PathBuf>,
    ) {
        for section in [
            "dependencies",
            "build-dependencies",
            "dev-dependencies",
            "replace",
        ] {
            if let Some(dependencies) = table.get(section).and_then(toml_edit::Item::as_table_like)
            {
                for (_, dependency) in dependencies.iter() {
                    if let Some(path) = dependency
                        .as_table_like()
                        .and_then(|dependency| manifest_string(dependency, "path"))
                    {
                        pending.push(parent.join(path).join("Cargo.toml"));
                    }
                }
            }
        }
        for section in ["target", "patch"] {
            if let Some(groups) = table.get(section).and_then(toml_edit::Item::as_table_like) {
                for (_, group) in groups.iter() {
                    if let Some(group) = group.as_table_like() {
                        if section == "target" {
                            dependency_manifests(group, parent, pending);
                        } else {
                            for (_, dependency) in group.iter() {
                                if let Some(path) = dependency
                                    .as_table_like()
                                    .and_then(|dependency| manifest_string(dependency, "path"))
                                {
                                    pending.push(parent.join(path).join("Cargo.toml"));
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    let mut pending = vec![source.join(manifest)];
    ensure!(
        !links.contains(&source.join(manifest).with_file_name("Cargo.lock")),
        "Cargo lock depends on a signed Git symlink"
    );
    let mut visited = std::collections::BTreeSet::new();
    while let Some(path) = pending.pop() {
        // Missing references remain Cargo's packaging error. Never parse an
        // unrelated fixture just because it has a Cargo.toml filename.
        if !path.is_file() {
            continue;
        }
        let path = fs::canonicalize(path)?;
        ensure!(
            path.starts_with(source),
            "Cargo manifest path escapes signed source"
        );
        ensure!(
            !links.contains(&path),
            "Cargo manifest depends on a signed Git symlink"
        );
        if !visited.insert(path.clone()) {
            continue;
        }
        let parent = path.parent().context("manifest has no parent")?;
        let manifest: toml_edit::DocumentMut = fs::read_to_string(&path)?.parse()?;
        inspect(
            source,
            parent,
            &toml_edit::Item::Table(manifest.as_table().clone()),
            None,
            links,
        )?;
        dependency_manifests(manifest.as_table(), parent, &mut pending);
        if let Some(package) = manifest
            .get("package")
            .and_then(toml_edit::Item::as_table_like)
            && let Some(workspace) = manifest_string(package, "workspace")
        {
            pending.push(parent.join(workspace).join("Cargo.toml"));
        }
        if let Some(workspace) = manifest
            .get("workspace")
            .and_then(toml_edit::Item::as_table_like)
        {
            dependency_manifests(workspace, parent, &mut pending);
            let excluded = string_array(workspace.get("exclude"))
                .into_iter()
                .map(|pattern| glob::Pattern::new(&pattern))
                .collect::<std::result::Result<Vec<_>, _>>()?;
            for member in string_array(workspace.get("members")) {
                let pattern = format!(
                    "{}/{}",
                    glob::Pattern::escape(&parent.to_string_lossy()),
                    member
                );
                for member in glob::glob(&pattern)? {
                    let member = member?;
                    let relative = member
                        .strip_prefix(parent)
                        .context("workspace member escapes root")?;
                    if !excluded
                        .iter()
                        .any(|pattern| pattern.matches_path(relative))
                    {
                        pending.push(member.join("Cargo.toml"));
                    }
                }
            }
        }
    }
    Ok(())
}

fn upload_metadata(
    manifest: &toml_edit::DocumentMut,
    members: &BTreeMap<String, CrateMember>,
    root: &str,
    name: &str,
    version: &str,
) -> Result<Value> {
    let package = manifest
        .get("package")
        .and_then(toml_edit::Item::as_table_like)
        .context("crate has no package table")?;
    ensure!(
        manifest_string(package, "name") == Some(name)
            && manifest_string(package, "version") == Some(version),
        "normalized crate name/version differs from trusted release selection"
    );
    let authorized = package.get("publish").is_none_or(|policy| {
        policy.as_bool() == Some(true)
            || policy.as_array().is_some_and(|registries| {
                registries
                    .iter()
                    .all(|registry| registry.as_str().is_some())
                    && registries
                        .iter()
                        .any(|registry| registry.as_str() == Some("crates-io"))
            })
    });
    ensure!(
        authorized,
        "signed package.publish does not authorize publication to crates.io"
    );
    let mut dependencies = Vec::new();
    let mut add_dependencies = |tables: &dyn toml_edit::TableLike,
                                target: Option<&str>|
     -> Result<()> {
        for (section, kind) in [
            ("dependencies", "normal"),
            ("build-dependencies", "build"),
            ("dev-dependencies", "dev"),
        ] {
            let Some(table) = tables.get(section).and_then(toml_edit::Item::as_table_like) else {
                continue;
            };
            for (dependency_name, item) in table.iter() {
                let dependency = item
                    .as_table_like()
                    .context("normalized dependency is not a table")?;
                let requirement = manifest_string(dependency, "version")
                    .context("normalized dependency has no version")?;
                semver::VersionReq::parse(requirement)?;
                let actual_name = manifest_string(dependency, "package").unwrap_or(dependency_name);
                let registry = manifest_string(dependency, "registry-index");
                ensure!(
                    registry.is_none()
                        || registry == Some("https://github.com/rust-lang/crates.io-index"),
                    "crate depends on an unsupported registry"
                );
                dependencies.push(json!({"name": actual_name, "version_req": requirement, "features": string_array(dependency.get("features")), "optional": dependency.get("optional").and_then(toml_edit::Item::as_bool).unwrap_or(false), "default_features": dependency.get("default-features").and_then(toml_edit::Item::as_bool).unwrap_or(true), "target": target, "kind": kind, "registry": null, "explicit_name_in_toml": (actual_name != dependency_name).then_some(dependency_name)}));
            }
        }
        Ok(())
    };
    add_dependencies(manifest.as_table(), None)?;
    if let Some(targets) = manifest
        .get("target")
        .and_then(toml_edit::Item::as_table_like)
    {
        for (target, table) in targets.iter() {
            add_dependencies(
                table.as_table_like().context("invalid target table")?,
                Some(target),
            )?;
        }
    }
    let features: BTreeMap<_, _> = manifest
        .get("features")
        .and_then(toml_edit::Item::as_table_like)
        .map(|table| {
            table
                .iter()
                .map(|(key, value)| (key.to_owned(), string_array(Some(value))))
                .collect()
        })
        .unwrap_or_default();
    let readme_file = manifest_string(package, "readme");
    let readme = readme_file
        .map(|file| {
            members
                .get(&format!("{root}/{file}"))
                .context("declared readme is absent")
                .and_then(|member| Ok(std::str::from_utf8(&member.contents)?.to_owned()))
        })
        .transpose()?;
    Ok(json!({
        "name": name, "vers": version, "deps": dependencies, "features": features,
        "authors": string_array(package.get("authors")), "description": manifest_string(package, "description"),
        "documentation": manifest_string(package, "documentation"), "homepage": manifest_string(package, "homepage"),
        "readme": readme, "readme_file": readme_file, "keywords": string_array(package.get("keywords")),
        "categories": string_array(package.get("categories")), "license": manifest_string(package, "license"),
        "license_file": manifest_string(package, "license-file"), "repository": manifest_string(package, "repository"),
        "badges": {}, "links": manifest_string(package, "links"), "rust_version": manifest_string(package, "rust-version")
    }))
}

pub fn exact_registry_record(record: &Value, name: &str, version: &str, checksum: &str) -> bool {
    record["version"]["crate"] == name
        && record["version"]["num"] == version
        && record["version"]["yanked"] == false
        && record["version"]["checksum"] == checksum
}

fn registry_record(client: &Client, name: &str, version: &str) -> Result<Option<Value>> {
    let response = client
        .get(format!("https://crates.io/api/v1/crates/{name}/{version}"))
        .send()?;
    if response.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    let response = response.error_for_status()?;
    let mut bytes = Vec::new();
    response.take(4 * 1024 * 1024 + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() <= 4 * 1024 * 1024,
        "registry response exceeds byte limit"
    );
    Ok(Some(serde_json::from_slice(&bytes)?))
}

fn upload_body(metadata: &Value, archive: &[u8]) -> Result<Vec<u8>> {
    let json = serde_json::to_vec(metadata)?;
    ensure!(
        archive.len() as u64 <= MAX_CRATE_BYTES,
        "upload archive exceeds byte limit"
    );
    let mut body = Vec::with_capacity(8 + json.len() + archive.len());
    body.extend_from_slice(&u32::try_from(json.len())?.to_le_bytes());
    body.extend(json);
    body.extend_from_slice(&u32::try_from(archive.len())?.to_le_bytes());
    body.extend_from_slice(archive);
    Ok(body)
}

fn publish_archive(
    client: &Client,
    token: Option<&str>,
    metadata: &Value,
    archive: &[u8],
    checksum: &str,
) -> Result<()> {
    publish_archive_with(
        metadata,
        archive,
        checksum,
        token,
        |name, version| registry_record(client, name, version),
        |token, metadata, archive| upload_archive(client, token, metadata, archive),
    )
}

/// Shared single/member/coordinated publication decision with injectable I/O.
/// Source, signature and artifact admission precede this transport stage.
pub fn publish_archive_with(
    metadata: &Value,
    archive: &[u8],
    checksum: &str,
    token: Option<&str>,
    registry: impl FnMut(&str, &str) -> Result<Option<Value>>,
    upload: impl FnMut(&str, &Value, &[u8]) -> Result<()>,
) -> Result<()> {
    publish_archive_with_reconciliation(
        metadata,
        archive,
        checksum,
        token,
        registry,
        upload,
        || std::thread::sleep(Duration::from_secs(30)),
    )
}

fn publish_archive_with_reconciliation(
    metadata: &Value,
    archive: &[u8],
    checksum: &str,
    token: Option<&str>,
    mut registry: impl FnMut(&str, &str) -> Result<Option<Value>>,
    mut upload: impl FnMut(&str, &Value, &[u8]) -> Result<()>,
    mut wait: impl FnMut(),
) -> Result<()> {
    let name = metadata["name"].as_str().context("missing upload name")?;
    let version = metadata["vers"]
        .as_str()
        .context("missing upload version")?;
    ensure!(
        hex::encode(Sha256::digest(archive)) == checksum,
        "verified archive checksum changed before upload"
    );
    ensure_crates_io_size(name, archive.len() as u64)?;
    if let Some(record) = registry(name, version)? {
        ensure!(
            exact_registry_record(&record, name, version, checksum),
            "registry conflict, yanked crate or checksum mismatch"
        );
        return Ok(());
    }
    let token = token
        .filter(|token| !token.is_empty())
        .context("publishing credential is required for a missing registry version")?;
    if let Err(upload_error) = upload(token, metadata, archive) {
        // A definite HTTP 4xx means the registry refused the upload, so there
        // is nothing to reconcile (408 is a timeout and stays uncertain).
        if let Some(status) = upload_error
            .downcast_ref::<reqwest::Error>()
            .and_then(reqwest::Error::status)
            .filter(|status| status.is_client_error() && status.as_u16() != 408)
        {
            bail!(
                "registry rejected upload (HTTP {}): {upload_error:#}",
                status.as_u16()
            );
        }
        // An upload may have committed even when its response is lost or
        // unreadable. Never repeat it in this invocation: reconcile only the
        // exact immutable registry identity, then let the caller's independent
        // Cargo-resolution gate prove that the archive is actually usable.
        for attempt in 0..20 {
            if let Ok(Some(record)) = registry(name, version) {
                ensure!(
                    exact_registry_record(&record, name, version, checksum),
                    "registry conflict, yanked crate or checksum mismatch after uncertain upload"
                );
                return Ok(());
            }
            if attempt < 19 {
                wait();
            }
        }
        return Err(upload_error.context("uncertain upload did not reconcile within the bounded wait; retain the original run and archive"));
    }
    Ok(())
}

fn upload_archive(client: &Client, token: &str, metadata: &Value, archive: &[u8]) -> Result<()> {
    upload_archive_at(
        client,
        "https://crates.io/api/v1/crates/new",
        token,
        metadata,
        archive,
    )
}

fn upload_archive_at(
    client: &Client,
    endpoint: &str,
    token: &str,
    metadata: &Value,
    archive: &[u8],
) -> Result<()> {
    let response = client
        .put(endpoint)
        .header(reqwest::header::AUTHORIZATION, token)
        .header(reqwest::header::CONTENT_TYPE, "application/octet-stream")
        .header(reqwest::header::ACCEPT, "application/json")
        .body(upload_body(metadata, archive)?)
        .send()?
        .error_for_status()?;
    let mut bytes = Vec::new();
    response.take(4 * 1024 * 1024 + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() <= 4 * 1024 * 1024,
        "upload response exceeds byte limit"
    );
    let result: Value = serde_json::from_slice(&bytes)?;
    ensure!(
        result.is_object()
            && (result.get("errors").is_none_or(Value::is_null)
                || result
                    .get("errors")
                    .and_then(Value::as_array)
                    .is_some_and(Vec::is_empty)),
        "registry rejected verified archive upload"
    );
    Ok(())
}

fn wait_for_registry(
    client: &Client,
    state: &Path,
    name: &str,
    version: &str,
    checksum: &str,
) -> Result<()> {
    let probe = state.join("probe");
    fs::create_dir_all(probe.join("src"))?;
    fs::write(probe.join("src/lib.rs"), "")?;
    fs::write(
        probe.join("Cargo.toml"),
        format!(
            "[package]\nname='simit-registry-probe'\nversion='0.0.0'\nedition='2021'\n[workspace]\n[dependencies]\n{name}={{version='={version}',registry='crates-io',default-features=false}}\n"
        ),
    )?;
    wait_for_registry_with(
        name,
        version,
        checksum,
        || registry_record(client, name, version),
        || {
            let _ = fs::remove_file(probe.join("Cargo.lock"));
            let fetch = data_command("timeout", state)?
                .args([
                    "--kill-after=5s",
                    "60s",
                    "cargo",
                    "fetch",
                    "--manifest-path",
                ])
                .arg(probe.join("Cargo.toml"))
                .output()?;
            if fetch.status.success() {
                return registry_resolution_matches(
                    &fs::read_to_string(probe.join("Cargo.lock"))?,
                    name,
                    version,
                    checksum,
                );
            }
            Ok(false)
        },
        || std::thread::sleep(Duration::from_secs(30)),
    )
}

pub fn registry_resolution_matches(
    lock: &str,
    name: &str,
    version: &str,
    checksum: &str,
) -> Result<bool> {
    let lock: toml_edit::DocumentMut = lock.parse()?;
    Ok(lock["package"]
        .as_array_of_tables()
        .context("probe lock has no packages")?
        .iter()
        .any(|package| {
            package.get("name").and_then(toml_edit::Item::as_str) == Some(name)
                && package.get("version").and_then(toml_edit::Item::as_str) == Some(version)
                && package.get("source").and_then(toml_edit::Item::as_str)
                    == Some("registry+https://github.com/rust-lang/crates.io-index")
                && package.get("checksum").and_then(toml_edit::Item::as_str) == Some(checksum)
        }))
}

pub fn wait_for_registry_with(
    name: &str,
    version: &str,
    checksum: &str,
    mut registry: impl FnMut() -> Result<Option<Value>>,
    mut resolve: impl FnMut() -> Result<bool>,
    mut wait: impl FnMut(),
) -> Result<()> {
    for attempt in 0..20 {
        if let Some(record) = registry()? {
            ensure!(
                exact_registry_record(&record, name, version, checksum),
                "registry accepted a different archive or yanked version"
            );
            if resolve()? {
                return Ok(());
            }
        }
        if attempt < 19 {
            wait();
        }
    }
    bail!("registry did not resolve and fetch the exact verified archive within the bounded wait")
}

#[cfg(test)]
mod tests {
    fn native_upload_logs(id: u64, attempt: u64, digest: &str, extra: &str) -> Vec<u8> {
        use std::io::Write;
        let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        zip.start_file(
            "validate/7_Upload native release archive.txt",
            zip::write::SimpleFileOptions::default(),
        )
        .unwrap();
        let log = format!(
            "2026-10-13T15:29:40Z SHA256 digest of uploaded artifact is {digest}\n2026-10-13T15:29:41Z Artifact native-release-native-{attempt} successfully finalized. Artifact ID {id}\n{extra}"
        );
        zip.write_all(log.as_bytes()).unwrap();
        zip.finish().unwrap().into_inner()
    }

    fn native_upload_step() -> Value {
        json!({"steps":[{"name":"Upload native release archive","number":7,"status":"completed","conclusion":"success"}]})
    }

    #[test]
    fn native_retry_rejects_replaced_archive_after_original_success() {
        let artifact = |id, attempt| {
            serde_json::from_value::<ReleaseArtifact>(json!({"id":id,"name":format!("native-release-native-{attempt}"),"expired":false,"digest":format!("sha256:{}", "a".repeat(64)),"workflow_run":null})).unwrap()
        };
        // Attempt 1 originally uploaded ID 1. A compromised qualification rerun
        // deletes it and recreates the same name with ID 4 before hosted ID 5.
        let artifacts = [artifact(4, 1), artifact(5, 2)];
        let selected = select_native_artifact(
            &artifacts,
            "native-release-native-",
            2,
            |attempt, artifact| {
                let logs = native_upload_logs(
                    if attempt == 1 { 1 } else { 5 },
                    attempt,
                    &"a".repeat(64),
                    "",
                );
                native_upload_matches_artifact(
                    artifact,
                    &native_upload_step(),
                    &logs,
                    "Upload native release archive",
                )
            },
        )
        .unwrap();
        assert_eq!(
            selected.id, 5,
            "a successful old attempt cannot attest replacement bytes"
        );
    }

    #[test]
    fn native_upload_proof_binds_digest_and_provider_step_not_candidate_echoes() {
        use std::io::Write;
        let artifact: ReleaseArtifact = serde_json::from_value(json!({"id":1,"name":"native-release-native-1","expired":false,"digest":format!("sha256:{}", "a".repeat(64)),"workflow_run":null})).unwrap();
        let job = native_upload_step();
        assert!(
            native_upload_matches_artifact(
                &artifact,
                &job,
                &native_upload_logs(1, 1, &"a".repeat(64), ""),
                "Upload native release archive"
            )
            .unwrap()
        );
        assert!(
            !native_upload_matches_artifact(
                &artifact,
                &job,
                &native_upload_logs(9, 1, &"a".repeat(64), ""),
                "Upload native release archive"
            )
            .unwrap()
        );
        assert!(
            !native_upload_matches_artifact(
                &artifact,
                &job,
                &native_upload_logs(1, 1, &"b".repeat(64), ""),
                "Upload native release archive"
            )
            .unwrap()
        );
        assert!(native_upload_matches_artifact(&artifact, &job, &native_upload_logs(1, 1, &"a".repeat(64), "2026-10-13T15:29:41Z Artifact native-release-native-1 successfully finalized. Artifact ID 1\n"), "Upload native release archive").is_err());
        let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        zip.start_file(
            "component-private/7_Upload native release archive.txt",
            zip::write::SimpleFileOptions::default(),
        )
        .unwrap();
        zip.write_all(format!("2026-10-13T15:29:40Z SHA256 digest of uploaded artifact is {}\n2026-10-13T15:29:41Z Artifact native-release-native-1 successfully finalized. Artifact ID 1\n", "a".repeat(64)).as_bytes()).unwrap();
        let forged = zip.finish().unwrap().into_inner();
        assert!(
            native_upload_matches_artifact(
                &artifact,
                &job,
                &forged,
                "Upload native release archive"
            )
            .is_err()
        );
        let mut wrong_step = job;
        wrong_step["steps"][0]["number"] = json!(8);
        assert!(
            native_upload_matches_artifact(
                &artifact,
                &wrong_step,
                &native_upload_logs(1, 1, &"a".repeat(64), ""),
                "Upload native release archive"
            )
            .is_err()
        );
    }

    #[test]
    fn native_upload_proof_reads_the_actual_pinned_action_log_protocol() {
        use std::io::Write;
        let artifact: ReleaseArtifact = serde_json::from_value(json!({"id":11_826_996_696_u64,"name":"primary-ci-integration-430a6d5be5027d10c80f34c1d9c47d013b0ce2e5-1","expired":false,"digest":"sha256:15206afe6e8a9dabe1b1e05cfa42a0883b99cad13428c729c498eb340d569fae","workflow_run":null})).unwrap();
        let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        zip.start_file(
            "validate/7_Upload native release archive.txt",
            zip::write::SimpleFileOptions::default(),
        )
        .unwrap();
        zip.write_all(include_bytes!(
            "../../tests/fixtures/native-upload-step.txt"
        ))
        .unwrap();
        let archive = zip.finish().unwrap().into_inner();
        assert!(
            native_upload_matches_artifact(
                &artifact,
                &native_upload_step(),
                &archive,
                "Upload native release archive"
            )
            .unwrap()
        );
    }

    #[test]
    fn native_retry_reuses_only_successful_hosted_builder_archives() {
        let current: ReleaseRun = serde_json::from_value(json!({
            "id": 42, "run_attempt": 3, "workflow_id": 7,
            "path": ".github/workflows/publish-npm-native.yaml", "event": "push",
            "status": "completed", "conclusion": "success", "head_branch": "native/v1.2.3", "head_sha": "b".repeat(40),
            "repository": {"id": 1, "full_name": "owner/repo"}, "head_repository": {"id": 1, "full_name": "owner/repo"}
        })).unwrap();
        let job = |attempt| json!({"name":"validate", "run_id":42, "run_attempt":attempt, "head_sha":"b".repeat(40), "status":"completed", "conclusion":"success", "runner_group_name":"GitHub Actions", "labels":["ubuntu-24.04"]});
        let artifact = |id, suffix: &str| {
            serde_json::from_value::<ReleaseArtifact>(json!({"id":id,"name":format!("native-release-native-{suffix}"),"expired":false,"digest":"sha256:abc","workflow_run":null})).unwrap()
        };
        let artifacts = vec![
            artifact(1, "1"),
            artifact(2, "2"),
            artifact(3, "3"),
            artifact(4, "01"),
        ];
        let mut queried = Vec::new();
        let selected = select_native_artifact(
            &artifacts,
            "native-release-native-",
            3,
            |attempt, _artifact| {
                queried.push(attempt);
                let mut prior = current.clone();
                prior.run_attempt = attempt;
                if attempt == 1 {
                    prior.conclusion = Some("failure".into());
                }
                native_attempt_succeeded(&current, &prior, attempt, &[job(attempt)])
            },
        )
        .unwrap();
        assert_eq!(
            selected.id, 2,
            "failed-attempt forgery must not win over original successful bytes"
        );
        assert_eq!(queried, vec![1, 2, 3]);
        assert!(
            select_native_artifact(&artifacts, "native-release-native-", 3, |_, _| Ok(false))
                .is_err()
        );
        let duplicates = vec![artifact(2, "2"), artifact(9, "2")];
        assert!(
            select_native_artifact(&duplicates, "native-release-native-", 3, |_, _| Ok(true))
                .is_err()
        );
        let mut prior = current.clone();
        prior.run_attempt = 2;
        for (key, value) in [
            ("conclusion", json!("failure")),
            ("runner_group_name", json!("Private runners")),
            ("run_attempt", json!(1)),
            ("head_sha", json!("c".repeat(40))),
            ("labels", json!(["self-hosted", "ubuntu-24.04"])),
        ] {
            let mut bad = job(2);
            bad[key] = value;
            assert!(
                !native_attempt_succeeded(&current, &prior, 2, &[bad]).unwrap(),
                "{key}"
            );
        }
        prior.head_sha = "c".repeat(40);
        assert!(native_attempt_succeeded(&current, &prior, 2, &[job(2)]).is_err());
    }

    #[test]
    fn native_archive_builder_is_independently_hosted() {
        let action = crate::render::ci::github_action_ref("actions/upload-artifact", "v7.0.2");
        let action = action.split(" #").next().unwrap();
        let unnamed = json!({"jobs":{"validate":{"runs-on":"ubuntu-24.04","steps":[{"uses":action,"with":{"name":"native-release-native-${{ github.run_attempt }}"}}]}}});
        assert_eq!(
            verify_native_builder(
                serde_yaml::to_string(&unnamed).unwrap().as_bytes(),
                "native"
            )
            .unwrap(),
            format!("Run {action}")
        );
        for runner in [
            "ubuntu-24.04",
            "self-hosted",
            "private-builder",
            "${{ inputs.runner }}",
        ] {
            let workflow = json!({"jobs":{"validate":{"runs-on":runner,"steps":[{"id":"native-upload","name":"Upload native release archive","uses":crate::render::ci::github_action_ref("actions/upload-artifact", "v7.0.2").split(" #").next().unwrap(),"with":{"name":"native-release-native-${{ github.run_attempt }}"}}]}}});
            assert_eq!(
                verify_native_builder(
                    &serde_yaml::to_string(&workflow).unwrap().into_bytes(),
                    "native"
                )
                .is_ok(),
                runner == "ubuntu-24.04"
            );
        }
        assert!(
            verify_native_builder(
                b"jobs: {validate: {runs-on: [self-hosted, ubuntu-24.04]}}",
                "native"
            )
            .is_err()
        );
        for (key, value) in [
            ("if", json!(false)),
            ("continue-on-error", json!(true)),
            (
                "with",
                json!({"name":"native-release-native-${{ github.run_attempt }}", "overwrite":true}),
            ),
        ] {
            let mut workflow = json!({"jobs":{"validate":{"runs-on":"ubuntu-24.04","steps":[{"id":"native-upload","name":"Upload native release archive","uses":crate::render::ci::github_action_ref("actions/upload-artifact", "v7.0.2").split(" #").next().unwrap(),"with":{"name":"native-release-native-${{ github.run_attempt }}"}}]}}});
            workflow["jobs"]["validate"]["steps"][0][key] = value;
            let error = verify_native_builder(
                serde_yaml::to_string(&workflow).unwrap().as_bytes(),
                "native",
            )
            .unwrap_err();
            assert!(
                error.to_string().contains("unconditional immutable upload"),
                "{error}"
            );
        }
    }
    use super::*;

    #[test]
    #[cfg(unix)]
    fn data_only_checkout_keeps_hook_links_inert_and_git_source_clean() {
        let state = TempDir::new().unwrap();
        let fixture = state.path().join("fixture");
        output(
            data_command("git", state.path())
                .unwrap()
                .arg("init")
                .arg(&fixture),
        )
        .unwrap();
        fs::write(fixture.join("README.md"), "regular source").unwrap();
        fs::create_dir(fixture.join("src")).unwrap();
        fs::write(fixture.join("src/lib.rs"), "pub fn safe() {}\n").unwrap();
        fs::write(fixture.join("Cargo.toml"), "[package]\nname='simit-inert-source-fixture'\nversion='1.0.0'\nedition='2021'\nlicense='MIT'\ninclude=['src/**','README.md']\n[workspace]\n").unwrap();
        output(
            data_command("cargo", state.path())
                .unwrap()
                .args(["generate-lockfile", "--offline", "--manifest-path"])
                .arg(fixture.join("Cargo.toml")),
        )
        .unwrap();
        let secret = state.path().join("outside-secret");
        fs::write(&secret, "must never appear in the checkout").unwrap();
        std::os::unix::fs::symlink(&secret, fixture.join(".pre-commit-config.yaml")).unwrap();
        output(
            data_command("git", state.path())
                .unwrap()
                .arg("-C")
                .arg(&fixture)
                .args(["add", "."]),
        )
        .unwrap();
        // Operator-authorized disposable fixture identity; never release metadata.
        output(
            data_command("git", state.path())
                .unwrap()
                .arg("-C")
                .arg(&fixture)
                .args([
                    "-c",
                    "user.name=Test",
                    "-c",
                    "user.email=test@example.com",
                    "-c",
                    "commit.gpgsign=false",
                    "commit",
                    "-m",
                    "fixture",
                ]),
        )
        .unwrap();
        let revision = output(
            data_command("git", state.path())
                .unwrap()
                .arg("-C")
                .arg(&fixture)
                .args(["rev-parse", "HEAD"]),
        )
        .unwrap();
        let revision = String::from_utf8(revision.stdout).unwrap();
        let packages = ["simit-inert-source-fixture".to_owned()];
        let archive_root = "simit-inert-source-fixture-1.0.0";
        let archive = state
            .path()
            .join(format!("target/package/{archive_root}.crate"));
        output(
            reconstruction_command(state.path(), &fixture, &packages)
                .unwrap()
                .arg("--offline"),
        )
        .unwrap();
        let candidate = fs::read(&archive).unwrap();
        let source = state.path().join("source");
        output(
            data_command("git", state.path())
                .unwrap()
                .arg("init")
                .arg(&source),
        )
        .unwrap();
        output(
            data_command("git", state.path())
                .unwrap()
                .arg("-C")
                .arg(&source)
                .arg("fetch")
                .arg(&fixture)
                .arg(revision.trim()),
        )
        .unwrap();
        checkout_signed_source(state.path(), &source, revision.trim()).unwrap();
        let tracked = output(
            data_command("git", state.path())
                .unwrap()
                .arg("-C")
                .arg(&source)
                .args(["ls-files", "--stage", "-z"]),
        )
        .unwrap();
        let links = super::super::source::validate_tree(&source, &tracked.stdout).unwrap();
        validate_manifest_paths_with_links(&source, &links).unwrap();
        output(
            reconstruction_command(state.path(), &source, &packages)
                .unwrap()
                .arg("--offline"),
        )
        .unwrap();
        let reconstructed = fs::read(archive).unwrap();
        verify_reconstructed_crate(&candidate, &reconstructed, archive_root).unwrap();
        let members = crate_members(&candidate, archive_root).unwrap();
        super::super::source::reject_link_members(
            &members,
            archive_root,
            &source,
            &links,
            &BTreeMap::default(),
        )
        .unwrap();
        assert!(!members.contains_key(&format!("{archive_root}/.pre-commit-config.yaml")));
        let link = source.join(".pre-commit-config.yaml");
        assert_eq!(links, std::collections::BTreeSet::from([link.clone()]));
        assert!(fs::symlink_metadata(&link).unwrap().is_file());
        assert_eq!(fs::read_to_string(&link).unwrap(), secret.to_str().unwrap());
        assert_eq!(
            fs::read_to_string(secret).unwrap(),
            "must never appear in the checkout"
        );
        let status = output(
            data_command("git", state.path())
                .unwrap()
                .arg("-C")
                .arg(&source)
                .args(["status", "--porcelain"]),
        )
        .unwrap();
        assert_eq!(status.stdout.as_slice(), b"");
    }

    #[test]
    fn manifest_and_lock_inputs_cannot_depend_on_inert_git_links() {
        let source = TempDir::new().unwrap();
        let root = source.path();
        for (declaration, path) in [
            ("[package]\nname='demo'\nversion='1.0.0'\n", "Cargo.toml"),
            ("[package]\nname='demo'\nversion='1.0.0'\n", "Cargo.lock"),
            (
                "[package]\nname='demo'\nversion='1.0.0'\nreadme='README.md'\n",
                "README.md",
            ),
            (
                "[package]\nname='demo'\nversion='1.0.0'\nlicense-file='LICENSE'\n",
                "LICENSE",
            ),
            (
                "[package]\nname='demo'\nversion='1.0.0'\nbuild='build.rs'\n",
                "build.rs",
            ),
            (
                "[package]\nname='demo'\nversion='1.0.0'\n[lib]\npath='src/lib.rs'\n",
                "src/lib.rs",
            ),
            ("[dependencies.other]\npath='other'\n", "other"),
        ] {
            fs::write(root.join("Cargo.toml"), declaration).unwrap();
            let links = std::collections::BTreeSet::from([root.join(path)]);
            assert!(
                validate_manifest_paths_with_links(root, &links).is_err(),
                "{path}"
            );
        }
        let child = root.join("member");
        fs::create_dir(&child).unwrap();
        fs::write(root.join("Cargo.toml"), "[workspace]\nmembers=['member']\n").unwrap();
        fs::write(
            child.join("Cargo.toml"),
            "[package]\nname='demo'\nversion='1.0.0'\nreadme='../README.md'\n",
        )
        .unwrap();
        assert!(
            validate_manifest_paths_with_links(
                root,
                &std::collections::BTreeSet::from([root.join("README.md")])
            )
            .is_err()
        );
    }

    #[test]
    fn isolated_reconstruction_rewrites_public_github_ssh_inputs_without_credentials() {
        let state = TempDir::new().unwrap();
        fs::create_dir(state.path().join("home")).unwrap();
        let repository = state.path().join("transport.git");
        output(
            data_command("git", state.path())
                .unwrap()
                .args(["init", "--bare"])
                .arg(&repository),
        )
        .unwrap();
        for original in [
            "ssh://git@github.com/owner/dependency.git",
            "git@github.com:owner/dependency.git",
        ] {
            output(
                data_command("git", state.path())
                    .unwrap()
                    .arg("--git-dir")
                    .arg(&repository)
                    .args(["config", "remote.origin.url", original]),
            )
            .unwrap();
            let resolved = output(
                data_command("git", state.path())
                    .unwrap()
                    .arg("--git-dir")
                    .arg(&repository)
                    .args(["remote", "get-url", "origin"]),
            )
            .unwrap();
            assert_eq!(
                String::from_utf8(resolved.stdout).unwrap().trim(),
                "https://github.com/owner/dependency.git"
            );
        }
        let cargo = data_command("cargo", state.path()).unwrap();
        assert!(
            cargo
                .get_envs()
                .any(|(key, value)| key == "CARGO_NET_GIT_FETCH_WITH_CLI"
                    && value == Some(std::ffi::OsStr::new("true")))
        );
        assert!(
            !cargo.get_envs().any(|(key, _)| key == "CRATES_IO_API_TOKEN"
                || key == "GITHUB_TOKEN"
                || key == "SSH_AUTH_SOCK"
                || key == "GIT_CONFIG_KEY_2")
        );
    }

    #[test]
    fn upload_metadata_enforces_the_signed_crates_io_publication_policy() {
        for (policy, allowed) in [
            ("", true),
            ("publish=false", false),
            ("publish=[]", false),
            ("publish=['private']", false),
            ("publish=['crates-io']", true),
            ("publish=['private','crates-io']", true),
            ("publish='crates-io'", false),
            ("publish=['crates-io',1]", false),
        ] {
            let manifest: toml_edit::DocumentMut =
                format!("[package]\nname='demo'\nversion='1.0.0'\n{policy}\n")
                    .parse()
                    .unwrap();
            assert_eq!(
                upload_metadata(&manifest, &BTreeMap::new(), "demo-1.0.0", "demo", "1.0.0").is_ok(),
                allowed,
                "{policy}"
            );
        }
    }

    #[test]
    fn metadata_named_dependencies_keep_their_real_escape_checks() {
        let source = TempDir::new().unwrap();
        for declaration in [
            "[dependencies.metadata]\npath='/outside'",
            "[workspace.dependencies.metadata]\npath='/outside'",
            "[target.'cfg(unix)'.dependencies.metadata]\npath='../outside'",
            "[patch.crates-io.metadata]\npath='/outside'",
        ] {
            fs::write(source.path().join("Cargo.toml"), declaration).unwrap();
            assert!(
                validate_manifest_paths(source.path()).is_err(),
                "{declaration}"
            );
        }
    }

    #[test]
    fn documented_publish_responses_are_accepted_by_the_real_http_transport() {
        use std::io::Write;
        use std::net::TcpListener;
        for (status, body, accepted) in [
            (
                200,
                r#"{"warnings":{"invalid_categories":[],"invalid_badges":[],"other":[]}}"#,
                true,
            ),
            (
                201,
                r#"{"warnings":{"other":["advisory"]},"errors":[]}"#,
                true,
            ),
            (200, r#"{"errors":[{"detail":"rejected"}]}"#, false),
            (403, r#"{"warnings":{}}"#, false),
            (200, "not json", false),
            (200, "null", false),
            (200, r#"{"errors":{"detail":"malformed"}}"#, false),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let address = listener.local_addr().unwrap();
            let server = std::thread::spawn(move || {
                let (mut socket, _) = listener.accept().unwrap();
                socket
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut request = [0; 4096];
                assert!(socket.read(&mut request).unwrap() > 0);
                write!(socket, "HTTP/1.1 {status} fixture\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
            });
            let client = Client::builder()
                .timeout(Duration::from_secs(5))
                .no_proxy()
                .build()
                .unwrap();
            let result = upload_archive_at(
                &client,
                &format!("http://{address}/api/v1/crates/new"),
                "disposable-fixture-token",
                &json!({"name":"fixture","vers":"0.1.0"}),
                b"verified archive",
            );
            server.join().unwrap();
            assert_eq!(result.is_ok(), accepted, "{status}: {body}: {result:?}");
        }
    }

    #[test]
    fn uncertain_uploads_reconcile_exact_registry_identity_without_reupload() {
        let archive = b"verified archive";
        let checksum = hex::encode(Sha256::digest(archive));
        let metadata = json!({"name":"fixture","vers":"0.1.0"});
        for final_record in [
            Some(
                json!({"version":{"crate":"fixture","num":"0.1.0","yanked":false,"checksum":checksum}}),
            ),
            Some(
                json!({"version":{"crate":"other","num":"0.1.0","yanked":false,"checksum":checksum}}),
            ),
            Some(
                json!({"version":{"crate":"fixture","num":"0.1.0","yanked":true,"checksum":checksum}}),
            ),
            Some(
                json!({"version":{"crate":"fixture","num":"0.1.0","yanked":false,"checksum":"foreign"}}),
            ),
            None,
        ] {
            let mut reads = 0;
            let mut uploads = 0;
            let mut waits = 0;
            let result = publish_archive_with_reconciliation(
                &metadata,
                archive,
                &checksum,
                Some("disposable-fixture-token"),
                |_, _| {
                    reads += 1;
                    if reads <= 2 {
                        Ok(None)
                    } else {
                        Ok(final_record.clone())
                    }
                },
                |_, _, _| {
                    uploads += 1;
                    bail!("lost upload reply")
                },
                || {
                    waits += 1;
                },
            );
            assert_eq!(
                result.is_ok(),
                final_record
                    .as_ref()
                    .is_some_and(|record| exact_registry_record(
                        record, "fixture", "0.1.0", &checksum
                    )),
                "{result:?}"
            );
            assert_eq!(uploads, 1);
            assert!(reads <= 21 && waits <= 19);
        }
    }

    #[test]
    fn oversized_archive_is_rejected_before_any_upload() {
        let archive = vec![0_u8; 10 * 1024 * 1024 + 1];
        let checksum = hex::encode(Sha256::digest(&archive));
        let mut uploads = 0;
        let error = publish_archive_with_reconciliation(
            &json!({"name":"fixture-ui","vers":"0.1.0"}),
            &archive,
            &checksum,
            Some("disposable-fixture-token"),
            |_, _| Ok(None),
            |_, _, _| {
                uploads += 1;
                Ok(())
            },
            || {},
        )
        .unwrap_err()
        .to_string();
        assert_eq!(uploads, 0);
        assert!(
            error.contains("fixture-ui")
                && error.contains("10485761")
                && error.contains("10485760"),
            "{error}"
        );
    }

    /// Upload through the real HTTP transport against a one-shot local server.
    fn upload_status(status: u16) -> (usize, usize, anyhow::Error) {
        use std::io::Write;
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut request = [0; 4096];
            assert!(socket.read(&mut request).unwrap() > 0);
            write!(
                socket,
                "HTTP/1.1 {status} fixture\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            )
            .unwrap();
        });
        let client = Client::builder()
            .timeout(Duration::from_secs(5))
            .no_proxy()
            .build()
            .unwrap();
        let archive = b"verified archive";
        let checksum = hex::encode(Sha256::digest(archive));
        let (mut uploads, mut waits) = (0, 0);
        let error = publish_archive_with_reconciliation(
            &json!({"name":"fixture","vers":"0.1.0"}),
            archive,
            &checksum,
            Some("disposable-fixture-token"),
            |_, _| Ok(None),
            |token, metadata, archive| {
                uploads += 1;
                upload_archive_at(
                    &client,
                    &format!("http://{address}/api/v1/crates/new"),
                    token,
                    metadata,
                    archive,
                )
            },
            || waits += 1,
        )
        .unwrap_err();
        server.join().unwrap();
        (uploads, waits, error)
    }

    #[test]
    fn definite_4xx_rejection_fails_immediately_without_reconciling() {
        for status in [403, 413] {
            let (uploads, waits, error) = upload_status(status);
            assert_eq!((uploads, waits), (1, 0), "{status}");
            assert!(
                error
                    .to_string()
                    .contains(&format!("registry rejected upload (HTTP {status})")),
                "{error:#}"
            );
        }
    }

    #[test]
    fn server_error_upload_still_reconciles() {
        let (uploads, waits, error) = upload_status(503);
        assert_eq!((uploads, waits), (1, 19));
        assert!(error.to_string().contains("uncertain upload"), "{error:#}");
    }

    #[test]
    fn free_form_metadata_does_not_authorize_or_reject_filesystem_reads() {
        let source = TempDir::new().unwrap();
        for section in ["package.metadata.tool", "workspace.metadata.tool"] {
            fs::write(source.path().join("Cargo.toml"), format!("[{section}]\npath='/api'\nbuild='external'\nworkspace='/outside'\nreadme='/etc/passwd'\nmembers=['/outside']\ninclude=['/outside']\nexclude=['/outside']\n")).unwrap();
            validate_manifest_paths(source.path()).unwrap();
        }
    }

    #[test]
    fn dry_run_source_omits_cargo_reserved_files_and_cargo_accepts_it() {
        let root = "demo-1.0.0";
        let member = |contents: &str| CrateMember {
            contents: contents.as_bytes().to_vec(),
            mode: 0o644,
        };
        // A packaged crate whose manifest declares no `include` list.
        let manifest = "[package]\nname = \"demo\"\nversion = \"1.0.0\"\nedition = \"2021\"\ndescription = \"d\"\nlicense = \"MIT\"\n";
        let lock = "version = 4\n\n[[package]]\nname = \"demo\"\nversion = \"1.0.0\"\n";
        let members = BTreeMap::from([
            (format!("{root}/Cargo.toml"), member(manifest)),
            (format!("{root}/Cargo.toml.orig"), member(manifest)),
            (
                format!("{root}/.cargo_vcs_info.json"),
                member("{\"git\":{\"sha1\":\"0\"},\"path_in_vcs\":\"\"}"),
            ),
            (format!("{root}/Cargo.lock"), member(lock)),
            (format!("{root}/src/lib.rs"), member("")),
        ]);
        let parent = TempDir::new().unwrap();
        let destination = parent.path().join("verified");
        fs::create_dir(&destination).unwrap();
        write_verified_source(&destination, root, &members).unwrap();
        assert!(!destination.join("Cargo.toml.orig").exists());
        assert!(!destination.join(".cargo_vcs_info.json").exists());
        assert_eq!(
            fs::read_to_string(destination.join("Cargo.lock")).unwrap(),
            lock
        );
        // Cargo's own packaging file walk is what rejected the reserved names.
        let listed = Command::new("cargo")
            .args([
                "package",
                "--list",
                "--locked",
                "--offline",
                "--allow-dirty",
            ])
            .arg("--manifest-path")
            .arg(destination.join("Cargo.toml"))
            .output()
            .unwrap();
        assert!(
            listed.status.success(),
            "{}",
            String::from_utf8_lossy(&listed.stderr)
        );
    }

    #[cfg(unix)]
    #[test]
    fn credential_free_extraction_preserves_verified_modes() {
        use std::os::unix::fs::PermissionsExt;
        let destination = TempDir::new().unwrap();
        let path = destination.path().join("script");
        for mode in [0o644, 0o755, 0o600] {
            let member = CrateMember {
                contents: b"verified".to_vec(),
                mode,
            };
            write_verified_member(&path, &member).unwrap();
            assert_eq!(fs::read(&path).unwrap(), member.contents);
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                mode
            );
        }
    }

    #[test]
    fn cargo_package_rooted_patterns_are_not_absolute_filesystem_reads() {
        let source = TempDir::new().unwrap();
        fs::write(
            source.path().join("Cargo.toml"),
            include_str!("../../Cargo.toml"),
        )
        .unwrap();
        validate_manifest_paths(source.path()).unwrap();
        for declaration in [
            "[package]\ninclude=['/src/**/*.rs', '!/src/generated.rs']\nexclude=['/target/**']",
            "[package]\ninclude=['/etc/passwd']",
        ] {
            fs::write(source.path().join("Cargo.toml"), declaration).unwrap();
            validate_manifest_paths(source.path()).unwrap();
        }
        for declaration in [
            "[package]\ninclude=['/../secret']",
            "[workspace]\nmembers=['/etc']",
            "[workspace]\nexclude=['/etc']",
            "[package]\nreadme='/etc/passwd'",
        ] {
            fs::write(source.path().join("Cargo.toml"), declaration).unwrap();
            assert!(
                validate_manifest_paths(source.path()).is_err(),
                "{declaration}"
            );
        }
    }

    #[test]
    fn manifest_reads_cannot_escape_the_signed_checkout() {
        let source = TempDir::new().unwrap();
        fs::write(
            source.path().join("Cargo.toml"),
            "[workspace]\nmembers=['member']\n",
        )
        .unwrap();
        fs::create_dir(source.path().join("member")).unwrap();
        for declaration in [
            "[package]\nreadme='/etc/passwd'",
            "[package]\nlicense-file='../../secret'",
            "[dependencies]\nother={path='../../other'}",
            "[[bin]]\nname='escape'\npath='../../outside.rs'",
            "[workspace]\nmembers=['../../other']",
            "[dependencies.metadata]\npath='../../other'",
        ] {
            fs::write(source.path().join("member/Cargo.toml"), declaration).unwrap();
            assert!(
                validate_manifest_paths(source.path()).is_err(),
                "{declaration}"
            );
        }
        fs::write(
            source.path().join("member/Cargo.toml"),
            "[package]\nreadme='../README.md'\n[dependencies]\nother={path='../other'}",
        )
        .unwrap();
        validate_manifest_paths(source.path()).unwrap();
    }

    #[test]
    fn manifest_validation_ignores_unreachable_cargo_fixtures_but_checks_the_graph() {
        let source = TempDir::new().unwrap();
        for directory in [
            "crates/selected",
            "crates/excluded",
            "fixtures/invalid",
            "local-dependency",
        ] {
            fs::create_dir_all(source.path().join(directory)).unwrap();
        }
        fs::write(
            source.path().join("Cargo.toml"),
            "[workspace]\nmembers=['crates/*']\nexclude=['crates/excluded']\n",
        )
        .unwrap();
        fs::write(source.path().join("crates/selected/Cargo.toml"), "[package]\nname='selected'\nversion='1.0.0'\n[dependencies]\nlocal={path='../../local-dependency'}\n").unwrap();
        fs::write(
            source.path().join("local-dependency/Cargo.toml"),
            "[package]\nname='local'\nversion='1.0.0'\n",
        )
        .unwrap();
        fs::write(
            source.path().join("fixtures/invalid/Cargo.toml"),
            "intentionally invalid toml [[",
        )
        .unwrap();
        fs::write(
            source.path().join("crates/excluded/Cargo.toml"),
            "[package]\nreadme='/outside'\n",
        )
        .unwrap();
        validate_manifest_paths(source.path()).unwrap();
        fs::write(
            source.path().join("local-dependency/Cargo.toml"),
            "[dependencies]\nescape={path='../../outside'}\n",
        )
        .unwrap();
        assert!(validate_manifest_paths(source.path()).is_err());
    }

    #[test]
    fn real_cargo_reconstruction_is_data_only_and_packages_unpublished_workspace_dependencies() {
        assert_data_only_workspace_reconstruction(false);
    }

    #[test]
    fn real_cargo_reconstruction_supports_directory_source_replacement_in_packaged_gates() {
        assert_data_only_workspace_reconstruction(true);
    }

    fn assert_data_only_workspace_reconstruction(directory_source: bool) {
        let state = TempDir::new().unwrap();
        for directory in [
            "home",
            "cargo-home",
            "source",
            "source/a/src",
            "source/b/src",
            "source/.cargo",
        ] {
            fs::create_dir_all(state.path().join(directory)).unwrap();
        }
        let source = state.path().join("source");
        fs::write(
            source.join("Cargo.toml"),
            "[workspace]\nmembers=['a','b']\nresolver='2'\n",
        )
        .unwrap();
        for name in ["a", "b"] {
            let dependencies = if name == "b" {
                "[dependencies]\nsimit-admission-unpublished-a={version='=0.1.0',path='../a'}\n"
            } else {
                ""
            };
            fs::write(source.join(format!("{name}/Cargo.toml")), format!("[package]\nname='simit-admission-unpublished-{name}'\nversion='0.1.0'\nedition='2021'\nlicense='MIT'\n{dependencies}")).unwrap();
            fs::write(
                source.join(format!("{name}/src/lib.rs")),
                "pub fn safe() {}\n",
            )
            .unwrap();
            fs::write(source.join(format!("{name}/build.rs")), "compile_error!(\"candidate build script must never compile during reconstruction\");\n").unwrap();
        }
        // Both declarations would fail or run candidate code if discovery used
        // the candidate cwd instead of the isolated publisher state.
        fs::write(source.join(".cargo/config.toml"), "[build]\nrustc='candidate-exfiltrator'\nrustc-wrapper='candidate-exfiltrator'\n[registry]\nglobal-credential-providers=['candidate-exfiltrator']\n").unwrap();
        fs::write(
            source.join("rust-toolchain.toml"),
            "[toolchain]\nchannel='candidate-selected-nonexistent-toolchain'\n",
        )
        .unwrap();
        validate_manifest_paths(&source).unwrap();
        output(
            data_command("cargo", state.path())
                .unwrap()
                .args(["generate-lockfile", "--offline", "--manifest-path"])
                .arg(source.join("Cargo.toml")),
        )
        .unwrap();
        if directory_source {
            // buildRustPackage supplies this trusted source shape. It must not
            // change the reconstruction registry or execute candidate config.
            fs::create_dir(state.path().join(".cargo")).unwrap();
            fs::create_dir(state.path().join("vendor")).unwrap();
            fs::write(state.path().join(".cargo/config.toml"), format!("[source.crates-io]\nreplace-with='qualification-vendor'\n[source.qualification-vendor]\ndirectory={:?}\n", state.path().join("vendor"))).unwrap();
        }
        let reconstruction = reconstruction_command(
            state.path(),
            &source,
            &[
                "simit-admission-unpublished-a".into(),
                "simit-admission-unpublished-b".into(),
            ],
        )
        .unwrap()
        .arg("--offline")
        .output()
        .unwrap();
        assert!(
            reconstruction.status.success(),
            "data-only packaging failed: {}",
            String::from_utf8_lossy(&reconstruction.stderr)
        );
        let root = "simit-admission-unpublished-b-0.1.0";
        let archive = fs::read(state.path().join(format!("target/package/{root}.crate"))).unwrap();
        let members = crate_members(&archive, root).unwrap();
        let lock = std::str::from_utf8(&members[&format!("{root}/Cargo.lock")].contents).unwrap();
        assert!(lock.contains("simit-admission-unpublished-a"));
        assert!(members.contains_key(&format!("{root}/build.rs")));
        let child = data_command("cargo", state.path()).unwrap();
        assert!(
            !child.get_envs().any(|(key, _)| key == "CRATES_IO_API_TOKEN"
                || key == "GITHUB_TOKEN"
                || key == "RUSTC_WRAPPER")
        );
    }

    #[test]
    fn signed_workflow_cannot_change_enrolled_authority_with_identical_triggers() {
        let enrolled = b"on:\n  push:\n    tags: ['[0-9]*']\npermissions:\n  contents: read\njobs:\n  build:\n    runs-on: ubuntu-24.04\n    steps:\n      - run: cargo package\n";
        let original: serde_yaml::Value = serde_yaml::from_slice(enrolled).unwrap();
        for mutation in [
            "permissions: {id-token: write}",
            "permissions: write-all",
            "jobs: {build: {permissions: {id-token: write}}}",
            "jobs: {build: {environment: simit-crates-io}}",
            "jobs: {build: {env: {TOKEN: '${{ secrets.TOKEN }}'}}}",
            "jobs: {build: {runs-on: atlas-nix-trusted}}",
            "jobs: {build: {steps: [{run: 'echo ${{ secrets.TOKEN }}'}]}}",
            "jobs: {extra: {runs-on: ubuntu-24.04, steps: [{run: 'echo bypass'}]}}",
        ] {
            let mut changed = original.clone();
            let patch: serde_yaml::Value = serde_yaml::from_str(mutation).unwrap();
            for (key, value) in patch.as_mapping().unwrap() {
                changed
                    .as_mapping_mut()
                    .unwrap()
                    .insert(key.clone(), value.clone());
            }
            assert_eq!(changed["on"], original["on"]);
            let bytes = serde_yaml::to_string(&changed).unwrap();
            assert!(
                verify_tag_only_source_workflow(bytes.as_bytes(), enrolled).is_err(),
                "accepted {mutation}"
            );
        }
        // YAML key ordering, comments and formatting carry no execution authority.
        let equivalent = b"# equivalent enrollment\njobs: {build: {steps: [{run: cargo package}], runs-on: ubuntu-24.04}}\npermissions: {contents: read}\non: {push: {tags: ['[0-9]*']}}\n";
        verify_tag_only_source_workflow(equivalent, enrolled).unwrap();
    }

    #[test]
    fn signed_source_cannot_replace_tag_enrollment_with_a_semver_branch_or_dispatch() {
        let enrolled = b"on:\n  push:\n    tags: ['[0-9]*']\n";
        verify_tag_only_source_workflow(enrolled, enrolled).unwrap();
        for changed in [
            &b"on:\n  push:\n    branches: ['1.2.3']\n"[..],
            &b"on:\n  push:\n    tags: ['[0-9]*']\n  workflow_dispatch:\n"[..],
        ] {
            assert!(verify_tag_only_source_workflow(changed, enrolled).is_err());
            assert!(verify_tag_only_source_workflow(changed, changed).is_err());
        }
    }

    #[test]
    fn independent_source_enrollment_keeps_exact_namespace_and_tag_only_authority() {
        let enrolled = b"on:\n  push:\n    tags: ['harbor-cache/v[0-9]*']\n";
        verify_tag_only_source_workflow_with_namespace(enrolled, enrolled, Some("harbor-cache"))
            .unwrap();
        assert!(verify_tag_only_source_workflow(enrolled, enrolled).is_err());
        assert!(
            verify_tag_only_source_workflow_with_namespace(enrolled, enrolled, Some("harbor-sdk"))
                .is_err()
        );
        for changed in [
            &b"on:\n  push:\n    tags: ['[0-9]*']\n"[..],
            &b"on:\n  push:\n    branches: ['harbor-cache/v1.2.3']\n"[..],
            &b"on:\n  push:\n    tags: ['harbor-cache/v[0-9]*']\n  workflow_dispatch:\n"[..],
            &b"on:\n  push:\n    tags: ['harbor-cache/v[0-9]*', 'harbor-sdk/v[0-9]*']\n"[..],
        ] {
            assert!(
                verify_tag_only_source_workflow_with_namespace(
                    changed,
                    changed,
                    Some("harbor-cache")
                )
                .is_err()
            );
        }
    }

    #[test]
    fn reusable_qualification_workflow_must_match_enrolled_definition() {
        let caller = b"\
on:
  push:
    tags: ['harbor-cache/v[0-9]*']
permissions:
  contents: read
jobs:
  qualified:
    permissions:
      contents: read
    uses: ./.github/workflows/release-qualification.yaml
  build:
    needs: [qualified]
    runs-on: ubuntu-24.04
    steps:
      - run: cargo package
";
        let enrolled_qual = b"\
on:
  workflow_call: {}
permissions:
  contents: read
jobs:
  component-rust:
    runs-on: ubuntu-24.04
    steps:
      - run: cargo test
  qualified:
    needs: [component-rust]
    runs-on: ubuntu-24.04
    steps:
      - run: 'true'
";
        let equivalent_qual = b"\
# comment & key-order equivalent
permissions: {contents: read}
jobs:
  qualified: {steps: [{run: 'true'}], runs-on: ubuntu-24.04, needs: [component-rust]}
  component-rust: {steps: [{run: cargo test}], runs-on: ubuntu-24.04}
on: {workflow_call: {}}
";
        verify_tag_only_source_workflow_with_namespace(caller, caller, Some("harbor-cache"))
            .unwrap();
        verify_referenced_reusable_workflows(caller, |path| {
            assert_eq!(path, ".github/workflows/release-qualification.yaml");
            Ok((equivalent_qual.to_vec(), enrolled_qual.to_vec()))
        })
        .unwrap();

        // Weakening or mutating the signed reusable qualification workflow must be rejected.
        let weakened_qual = b"\
on:
  workflow_call: {}
permissions:
  contents: read
jobs:
  qualified:
    runs-on: ubuntu-24.04
    steps:
      - run: 'true'
";
        let err = verify_referenced_reusable_workflows(caller, |_| {
            Ok((weakened_qual.to_vec(), enrolled_qual.to_vec()))
        })
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("differs from independently enrolled"),
            "unexpected error: {err}"
        );

        // Local reusable workflow references outside .github/workflows/ must be rejected.
        let bad_caller = b"\
on:
  push:
    tags: ['harbor-cache/v[0-9]*']
jobs:
  qualified:
    uses: ./.github/workflows/../evil.yaml
";
        assert!(
            verify_referenced_reusable_workflows(bad_caller, |_| {
                unreachable!("invalid path must fail before loading")
            })
            .is_err()
        );

        // Nested local reusable workflows are verified transitively.
        let nested_outer = b"\
on:
  workflow_call: {}
jobs:
  inner:
    uses: ./.github/workflows/release-inner.yaml
";
        let nested_inner_enrolled = b"\
on:
  workflow_call: {}
jobs:
  check:
    runs-on: ubuntu-24.04
    steps:
      - run: cargo test
";
        let nested_inner_weakened = b"\
on:
  workflow_call: {}
jobs:
  check:
    runs-on: ubuntu-24.04
    steps:
      - run: 'true'
";
        assert!(
            verify_referenced_reusable_workflows(caller, |path| match path {
                ".github/workflows/release-qualification.yaml" => {
                    Ok((nested_outer.to_vec(), nested_outer.to_vec()))
                }
                ".github/workflows/release-inner.yaml" => {
                    Ok((
                        nested_inner_weakened.to_vec(),
                        nested_inner_enrolled.to_vec(),
                    ))
                }
                other => panic!("unexpected reusable workflow path: {other}"),
            })
            .is_err()
        );
    }

    #[test]
    fn older_signed_commit_with_weaker_reusable_qualification_is_rejected() {
        let temp = TempDir::new().unwrap();
        let state = temp.path().join("state");
        let repo = temp.path().join("source");
        let trusted = temp.path().join("trusted");
        fs::create_dir_all(&state).unwrap();
        fs::create_dir_all(repo.join(".github/workflows")).unwrap();
        fs::create_dir_all(trusted.join(".github/workflows")).unwrap();

        let caller = "\
on:
  push:
    tags: ['worker/v[0-9]*']
permissions:
  contents: read
jobs:
  qualified:
    permissions:
      contents: read
    uses: ./.github/workflows/release-qualification.yaml
";
        let weaker_qual = "\
on:
  workflow_call: {}
jobs:
  qualified:
    runs-on: ubuntu-24.04
    steps:
      - run: 'true'
";
        let enrolled_qual = "\
on:
  workflow_call: {}
jobs:
  component-rust:
    runs-on: ubuntu-24.04
    steps:
      - run: cargo test
  qualified:
    needs: [component-rust]
    runs-on: ubuntu-24.04
    steps:
      - run: 'true'
";
        let git = |args: &[&str]| {
            let out = Command::new("git")
                .current_dir(&repo)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?} failed: {out:?}");
            String::from_utf8(out.stdout).unwrap().trim().to_owned()
        };
        git(&["init", "-b", "trunk"]);
        git(&["config", "user.name", "Test"]);
        git(&["config", "user.email", "test@example.invalid"]);
        git(&["config", "commit.gpgsign", "false"]);

        fs::write(
            repo.join(".github/workflows/publish-crate-worker.yaml"),
            caller,
        )
        .unwrap();
        fs::write(
            repo.join(".github/workflows/release-qualification.yaml"),
            weaker_qual,
        )
        .unwrap();
        git(&["add", "."]);
        git(&[
            "commit",
            "-m",
            "older release revision with weaker qualification",
        ]);
        let older_sha = git(&["rev-parse", "HEAD"]);

        fs::write(
            repo.join(".github/workflows/release-qualification.yaml"),
            enrolled_qual,
        )
        .unwrap();
        git(&["add", "."]);
        git(&["commit", "-m", "strengthen qualification graph"]);
        let enrolled_sha = git(&["rev-parse", "HEAD"]);

        fs::write(
            trusted.join(".github/workflows/publish-crate-worker.yaml"),
            caller,
        )
        .unwrap();
        fs::write(
            trusted.join(".github/workflows/release-qualification.yaml"),
            enrolled_qual,
        )
        .unwrap();

        // Enrolled commit passes admission.
        verify_referenced_reusable_workflows_from_git(
            &state,
            &repo,
            &trusted,
            &enrolled_sha,
            caller.as_bytes(),
        )
        .unwrap();

        // Older reachable commit with identical caller but weaker release-qualification.yaml fails.
        let err = verify_referenced_reusable_workflows_from_git(
            &state,
            &repo,
            &trusted,
            &older_sha,
            caller.as_bytes(),
        )
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("differs from independently enrolled"),
            "expected mismatch error, got: {err}"
        );
    }

    #[test]
    fn registry_acceptance_requires_exact_unyanked_checksum() {
        let original = json!({"version":{"crate":"demo","num":"1.0.0","yanked":false,"checksum":"a".repeat(64)}});
        assert!(exact_registry_record(
            &original,
            "demo",
            "1.0.0",
            &"a".repeat(64)
        ));
        for (key, value) in [
            ("crate", json!("other")),
            ("num", json!("1.0.1")),
            ("yanked", json!(true)),
            ("checksum", json!("b".repeat(64))),
        ] {
            let mut changed = original.clone();
            changed["version"][key] = value;
            assert!(!exact_registry_record(
                &changed,
                "demo",
                "1.0.0",
                &"a".repeat(64)
            ));
        }
    }

    #[test]
    fn registry_wire_body_contains_only_metadata_and_verified_crate_bytes() {
        let metadata = json!({"name":"demo","vers":"1.0.0"});
        let body = upload_body(&metadata, b"verified crate").unwrap();
        let metadata_len = u32::from_le_bytes(body[..4].try_into().unwrap()) as usize;
        assert_eq!(
            serde_json::from_slice::<Value>(&body[4..4 + metadata_len]).unwrap(),
            metadata
        );
        let offset = 4 + metadata_len;
        assert_eq!(
            u32::from_le_bytes(body[offset..offset + 4].try_into().unwrap()),
            14
        );
        assert_eq!(&body[offset + 4..], b"verified crate");
    }

    #[test]
    fn upload_metadata_preserves_renamed_optional_target_and_build_dependencies() {
        let manifest = r"[package]
name='demo'
version='1.0.0'
license='MIT'
[dependencies.alias]
package='actual'
version='1'
optional=true
default-features=false
features=['x']
[target.'cfg(unix)'.build-dependencies.builder]
version='2'
[features]
default=['dep:alias']
"
        .parse()
        .unwrap();
        let metadata =
            upload_metadata(&manifest, &BTreeMap::new(), "demo-1.0.0", "demo", "1.0.0").unwrap();
        assert_eq!(metadata["deps"][0]["name"], "actual");
        assert_eq!(metadata["deps"][0]["explicit_name_in_toml"], "alias");
        assert_eq!(metadata["deps"][0]["optional"], true);
        assert_eq!(metadata["deps"][0]["default_features"], false);
        assert_eq!(metadata["deps"][1]["kind"], "build");
        assert_eq!(metadata["deps"][1]["target"], "cfg(unix)");
        assert_eq!(metadata["features"]["default"], json!(["dep:alias"]));
    }
}
#[test]
fn signed_tag_identity_rejects_namespaced_aliases() {
    let state = tempfile::tempdir().unwrap();
    for directory in ["home", "cargo-home", "gpg"] {
        fs::create_dir(state.path().join(directory)).unwrap();
    }
    output(data_command("gpg", state.path()).unwrap().args([
        "--batch",
        "--pinentry-mode",
        "loopback",
        "--passphrase",
        "",
        "--quick-generate-key",
        "Publisher fixture <publisher@example.invalid>",
        "ed25519",
        "sign",
        "0",
    ]))
    .unwrap();
    let source = state.path().join("source");
    output(
        data_command("git", state.path())
            .unwrap()
            .arg("init")
            .arg(&source),
    )
    .unwrap();
    let git = |args: &[&str]| {
        output(
            data_command("git", state.path())
                .unwrap()
                .arg("-C")
                .arg(&source)
                .args([
                    "-c",
                    "user.name=Publisher fixture",
                    "-c",
                    "user.email=publisher@example.invalid",
                ])
                .args(args),
        )
        .unwrap()
    };
    git(&["commit", "--allow-empty", "-m", "fixture"]);
    let sha = String::from_utf8(git(&["rev-parse", "HEAD"]).stdout).unwrap();
    git(&[
        "-c",
        "user.signingkey=publisher@example.invalid",
        "tag",
        "-s",
        "component-a/v1.2.3",
        "-m",
        "signed release",
    ]);
    let object =
        String::from_utf8(git(&["rev-parse", "refs/tags/component-a/v1.2.3"]).stdout).unwrap();
    git(&["update-ref", "refs/tags/component-b/v1.2.3", object.trim()]);
    // Git validates the same genuine signature under either ref name.
    git(&["verify-tag", "refs/tags/component-b/v1.2.3"]);
    verify_signed_tag_identity(state.path(), &source, "component-a/v1.2.3", sha.trim()).unwrap();
    assert!(
        verify_signed_tag_identity(state.path(), &source, "component-b/v1.2.3", sha.trim())
            .is_err()
    );
    assert!(
        verify_signed_tag_identity(state.path(), &source, "component-a/v1.2.3", &"f".repeat(40))
            .is_err()
    );
}

#[test]
fn signed_source_must_be_reachable_from_the_default_branch() {
    let state = tempfile::tempdir().unwrap();
    for directory in ["home", "cargo-home", "gpg"] {
        fs::create_dir(state.path().join(directory)).unwrap();
    }
    output(data_command("gpg", state.path()).unwrap().args([
        "--batch",
        "--pinentry-mode",
        "loopback",
        "--passphrase",
        "",
        "--quick-generate-key",
        "Publisher fixture <publisher@example.invalid>",
        "ed25519",
        "sign",
        "0",
    ]))
    .unwrap();
    let work = state.path().join("work");
    output(
        data_command("git", state.path())
            .unwrap()
            .arg("init")
            .arg(&work),
    )
    .unwrap();
    let git = |args: &[&str]| {
        output(
            data_command("git", state.path())
                .unwrap()
                .arg("-C")
                .arg(&work)
                .args([
                    "-c",
                    "user.name=Publisher fixture",
                    "-c",
                    "user.email=publisher@example.invalid",
                    "-c",
                    "user.signingkey=publisher@example.invalid",
                ])
                .args(args),
        )
        .unwrap()
    };
    fs::write(work.join("file"), "on trunk").unwrap();
    git(&["add", "file"]);
    git(&["commit", "-m", "on trunk"]);
    git(&["branch", "-M", "trunk"]);
    git(&["tag", "-s", "v1.0.0", "-m", "signed on trunk"]);
    let trunk_sha = String::from_utf8(git(&["rev-parse", "HEAD"]).stdout).unwrap();
    git(&["checkout", "-b", "side"]);
    fs::write(work.join("file"), "off trunk").unwrap();
    git(&["commit", "-am", "off trunk"]);
    git(&["tag", "-s", "v2.0.0", "-m", "signed off trunk"]);
    let off_trunk_sha = String::from_utf8(git(&["rev-parse", "HEAD"]).stdout).unwrap();

    let origin = state.path().join("origin.git");
    output(
        data_command("git", state.path())
            .unwrap()
            .args(["init", "--bare"])
            .arg(&origin),
    )
    .unwrap();
    let origin_url = format!("file://{}", origin.display());
    git(&[
        "push",
        &origin_url,
        "refs/heads/trunk:refs/heads/trunk",
        "refs/heads/side:refs/heads/side",
        "refs/tags/v1.0.0:refs/tags/v1.0.0",
        "refs/tags/v2.0.0:refs/tags/v2.0.0",
    ]);

    let source = state.path().join("source");
    output(
        data_command("git", state.path())
            .unwrap()
            .arg("init")
            .arg(&source),
    )
    .unwrap();
    output(
        data_command("git", state.path())
            .unwrap()
            .arg("-C")
            .arg(&source)
            .args(["remote", "add", "origin", &origin_url]),
    )
    .unwrap();
    output(
        data_command("git", state.path())
            .unwrap()
            .arg("-C")
            .arg(&source)
            .args([
                "fetch",
                "--no-tags",
                "origin",
                "refs/tags/v1.0.0:refs/tags/v1.0.0",
                "refs/tags/v2.0.0:refs/tags/v2.0.0",
            ]),
    )
    .unwrap();
    let fetch = || data_command("git", state.path());
    verify_source_reachable_from_default_branch(
        state.path(),
        &source,
        "trunk",
        trunk_sha.trim(),
        &fetch,
    )
    .unwrap();
    assert!(
        verify_source_reachable_from_default_branch(
            state.path(),
            &source,
            "trunk",
            off_trunk_sha.trim(),
            &fetch,
        )
        .is_err()
    );
    // A missing provider branch must fail closed rather than skip admission.
    assert!(
        verify_source_reachable_from_default_branch(
            state.path(),
            &source,
            "absent",
            trunk_sha.trim(),
            &fetch,
        )
        .is_err()
    );
}
