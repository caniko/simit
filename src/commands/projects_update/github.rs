//! GitHub Actions adapter. Provider identifiers and API location come from policy.
use super::schema::{
    AdapterRequest, AdapterResponse, Change, Check, Requirement, credential_bytes,
};
use crate::render::ci::k8s_profile;
use crate::render::ci::step_conditions::{
    PushOutcome, StepCondition, is_declared_k8s_runner_scoped_step, is_optional_step,
};
use anyhow::{Context, Result, ensure};
use base64::Engine;
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    io::Read,
    time::Duration,
};

pub(super) struct Api {
    client: reqwest::blocking::Client,
    base: url::Url,
    token: Option<String>,
    accept: &'static str,
}
impl Api {
    /// One bearer credential per API root; adapters never share tokens across origins.
    pub(super) fn with(
        base: &str,
        credential: Option<&std::path::Path>,
        accept: &'static str,
    ) -> Result<Self> {
        let base = url::Url::parse(&format!("{}/", base.trim_end_matches('/')))?;
        ensure!(
            base.scheme() == "https" && base.username().is_empty() && base.password().is_none(),
            "adapter API requires credential-free HTTPS"
        );
        let token = credential
            .map(|path| {
                String::from_utf8(credential_bytes(path)?).context("API credential is not UTF-8")
            })
            .transpose()?
            .map(|s| s.trim().to_owned());
        let client = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        Ok(Self {
            client,
            base,
            token,
            accept,
        })
    }
    pub(super) fn get(&self, path: &str) -> Result<Value> {
        self.send(self.client.get(self.base.join(path)?))
    }
    fn write(&self, method: &str, path: &str, body: &Value) -> Result<Value> {
        let method = reqwest::Method::from_bytes(method.as_bytes())?;
        self.send(
            self.client
                .request(method, self.base.join(path)?)
                .json(body),
        )
    }
    fn send(&self, request: reqwest::blocking::RequestBuilder) -> Result<Value> {
        let mut request = request
            .header("User-Agent", "simit-updater")
            .header("Accept", self.accept);
        if let Some(token) = &self.token {
            request = request.bearer_auth(token);
        }
        let response = request
            .send()
            .with_context(|| format!("{} transport failed", self.base))?;
        ensure!(
            response.status().is_success(),
            "{} returned {}",
            self.base,
            response.status()
        );
        let mut bytes = Vec::new();
        response
            .take(crate::review::MAX_JSON_BYTES + 1)
            .read_to_end(&mut bytes)?;
        ensure!(
            bytes.len() as u64 <= crate::review::MAX_JSON_BYTES,
            "{} response too large",
            self.base
        );
        Ok(serde_json::from_slice(&bytes)?)
    }
    fn admit_classic(&self, repository: &str, branch: &str, pull_request: bool) -> Result<()> {
        let (owner, name) = repository
            .split_once('/')
            .context("missing repository owner")?;
        // GitHub Enterprise Server puts GraphQL at /api/graphql, beside REST
        // /api/v3; other configured API roots use the relative /graphql route.
        let endpoint = self.base.join(if self.base.path().ends_with("/v3/") {
            "../graphql"
        } else {
            "graphql"
        })?;
        admit_classic_rules(branch, pull_request, |cursor| {
            self.send(self.client.post(endpoint.clone()).json(&serde_json::json!({
            "query":"query($owner:String!,$name:String!,$cursor:String){repository(owner:$owner,name:$name){branchProtectionRules(first:100,after:$cursor){totalCount nodes{id pattern restrictsPushes blocksCreations requiresCommitSignatures requiresApprovingReviews} pageInfo{hasNextPage endCursor}}}}",
            "variables":{"owner":owner,"name":name,"cursor":cursor}
        })))
        })
    }
}

fn list(path: &str, key: &str, get: &impl Fn(&str) -> Result<Value>) -> Result<Value> {
    collection(key, |page| {
        let separator = if path.contains('?') { '&' } else { '?' };
        get(&format!("{path}{separator}per_page=100&page={page}"))
    })
}

fn collection(key: &str, mut page: impl FnMut(u32) -> Result<Value>) -> Result<Value> {
    let mut result = Vec::new();
    let mut reported = None;
    for index in 1..=20 {
        let mut value = page(index)?;
        let entries = if key.is_empty() {
            value.as_array()
        } else {
            let count = number(&value, "/total_count")?;
            ensure!(
                reported.is_none_or(|previous| previous == count),
                "GitHub collection count changed during pagination"
            );
            reported = Some(count);
            value[key].as_array()
        }
        .context("missing GitHub collection")?;
        let complete = entries.len() < 100;
        result.extend(entries.iter().cloned());
        if complete {
            if key.is_empty() {
                return Ok(Value::Array(result));
            }
            ensure!(
                reported == Some(result.len() as u64),
                "incomplete GitHub collection inventory"
            );
            value[key] = Value::Array(result);
            return Ok(value);
        }
    }
    anyhow::bail!("GitHub collection exceeds adapter pagination ceiling")
}

pub(super) fn text(value: &Value, key: &str) -> Result<String> {
    Ok(value
        .pointer(key)
        .and_then(Value::as_str)
        .with_context(|| format!("missing API field {key}"))?
        .to_owned())
}
pub(super) fn number(value: &Value, key: &str) -> Result<u64> {
    value
        .pointer(key)
        .and_then(Value::as_u64)
        .with_context(|| format!("missing API field {key}"))
}
pub(super) fn encoded(value: &str) -> String {
    url::form_urlencoded::byte_serialize(value.as_bytes()).collect()
}

pub(super) fn branch_pattern(pattern: &str, branch: &str) -> Result<bool> {
    // ponytail: only literal names and * / ** patterns are admitted. Reject
    // richer GitHub/Forgejo/Crow syntax until it has a provider-native evaluator.
    ensure!(
        !pattern.is_empty()
            && !pattern.contains(['!', '?', '+', '[', ']', '{', '}', '(', ')', '\\']),
        "unsupported branch filter pattern"
    );
    Ok(glob::Pattern::new(pattern)?.matches_with(
        branch,
        glob::MatchOptions {
            case_sensitive: true,
            require_literal_separator: true,
            require_literal_leading_dot: false,
        },
    ))
}

fn admit_branch(trigger: &serde_yaml::Value, branch: &str) -> Result<()> {
    ensure!(
        trigger.is_null() || trigger.is_mapping(),
        "invalid push trigger configuration"
    );
    ensure!(
        trigger.get("paths").is_none() && trigger.get("paths-ignore").is_none(),
        "path-filtered push workflows require an adapter with exact-change trigger admission"
    );
    let branches = trigger.get("branches");
    let ignored = trigger.get("branches-ignore");
    ensure!(
        branches.is_none() || ignored.is_none(),
        "workflow combines incompatible branch filters"
    );
    ensure!(
        branches.is_some()
            || ignored.is_some()
            || (trigger.get("tags").is_none() && trigger.get("tags-ignore").is_none()),
        "tag-only workflow cannot qualify a branch update"
    );
    let mut admitted = branches.is_none();
    if let Some(patterns) = branches {
        for value in patterns.as_sequence().context("invalid branches filter")? {
            let pattern = value.as_str().context("non-string branch filter")?;
            let (negated, pattern) = pattern
                .strip_prefix('!')
                .map_or((false, pattern), |p| (true, p));
            if branch_pattern(pattern, branch)? {
                admitted = !negated;
            }
        }
    }
    if let Some(patterns) = ignored {
        for value in patterns
            .as_sequence()
            .context("invalid branches-ignore filter")?
        {
            if branch_pattern(value.as_str().context("non-string branch filter")?, branch)? {
                admitted = false;
            }
        }
    }
    ensure!(
        admitted,
        "owned workflow excludes qualification branch {branch}"
    );
    Ok(())
}

/// Exact bytes from a GitHub/Forgejo contents API file object.
pub(super) fn workflow_bytes(path: &str, file: &Value) -> Result<Vec<u8>> {
    ensure!(
        file["path"] == path && file["type"] == "file" && file["encoding"] == "base64",
        "workflow source inventory is incomplete"
    );
    let content = text(file, "/content")?;
    Ok(base64::engine::general_purpose::STANDARD.decode(content.replace(['\r', '\n'], ""))?)
}

fn workflow_source(path: &str, file: &Value) -> Result<serde_yaml::Value> {
    Ok(serde_yaml::from_slice(&workflow_bytes(path, file)?)?)
}

/// What a source-bound step must conclude on the qualified push run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StepOutcome {
    Success,
    Skipped,
    /// A generator-declared optional step: either outcome is fine.
    Either,
}

impl StepOutcome {
    fn admits(self, conclusion: &Value) -> bool {
        match conclusion.as_str() {
            Some("success") => self != Self::Skipped,
            Some("skipped") => self != Self::Success,
            _ => false,
        }
    }
}

/// Expected outcome of every step of one source job, by API step number.
type StepOutcomes = BTreeMap<u64, (String, StepOutcome)>;

#[derive(Default)]
struct PushSteps {
    /// Every API job name of the run, once any job is source-bound.
    jobs: Option<BTreeSet<String>>,
    /// Source-bound step outcomes by API job name.
    bound: BTreeMap<String, StepOutcomes>,
}

/// Whether a step can be skipped in a job that succeeded, so that its outcome
/// must be bound to the source. A step without a condition, or with one that
/// holds in every successful job, always runs, and `admit_run` requires every
/// unbound step to succeed.
fn needs_binding(step: &serde_yaml::Value) -> bool {
    step.get("if").is_some_and(|condition| {
        !condition
            .as_str()
            .and_then(StepCondition::parse)
            .is_some_and(StepCondition::always_runs)
    })
}

/// The outcome the generator's declarations prove for a step on a push. No
/// expression is evaluated: a condition is one the generator declares, the
/// step is a declared optional one, or admission fails.
fn step_outcome(step: &serde_yaml::Value, default_branch: bool) -> Result<StepOutcome> {
    let Some(condition) = step.get("if") else {
        return Ok(StepOutcome::Success);
    };
    if is_optional_step(step) {
        return Ok(StepOutcome::Either);
    }
    let condition = condition
        .as_str()
        .context("conditional jobs or steps need a literal predicate")?;
    // Inputs are absent on push, hence false:
    // https://docs.github.com/en/actions/reference/workflows-and-actions/contexts#inputs-context
    let parsed_condition = StepCondition::parse(condition)
        .context("conditional jobs or steps require an adapter with a proven push predicate")?;
    Ok(match parsed_condition.push_outcome() {
        PushOutcome::Runs => StepOutcome::Success,
        PushOutcome::DefaultBranch if default_branch => StepOutcome::Success,
        PushOutcome::DefaultBranch | PushOutcome::Skipped => StepOutcome::Skipped,
        PushOutcome::RunnerScoped => {
            ensure!(
                is_declared_k8s_runner_scoped_step(parsed_condition, step),
                "runner-scoped condition is only admitted for declared canix-k8s-v1 infrastructure steps"
            );
            StepOutcome::Either
        }
    })
}

/// Replace every `${{ matrix.KEY }}` of a job name with the row's literal.
fn expand_job_name(template: &str, row: &serde_yaml::Mapping) -> Result<String> {
    let mut name = String::new();
    let mut rest = template;
    while let Some((head, tail)) = rest.split_once("${{") {
        let (expression, tail) = tail
            .split_once("}}")
            .context("conditional matrix job names need closed expressions")?;
        let value = expression
            .trim()
            .strip_prefix("matrix.")
            .and_then(|key| row.get(serde_yaml::Value::String(key.into())))
            .and_then(serde_yaml::Value::as_str)
            .filter(|value| !value.is_empty() && !value.contains("${{"))
            .context("conditional matrix job names need literal matrix values")?;
        name.push_str(head);
        name.push_str(value);
        rest = tail;
    }
    Ok(name + rest)
}

/// The API job names a source job reports, when its source proves them: a
/// literal name, or one name per row of a static include-only matrix. A row
/// names its job through the job's `${{ matrix.KEY }}` template or, without a
/// `name`, through GitHub's native expansion of a system/runner row.
fn job_names(id: &serde_yaml::Value, job: &serde_yaml::Value) -> Result<BTreeSet<String>> {
    let name = job
        .get("name")
        .unwrap_or(id)
        .as_str()
        .filter(|name| !name.is_empty())
        .context("conditional steps need a literal job name")?;
    let Some(matrix) = job
        .get("strategy")
        .and_then(|strategy| strategy.get("matrix"))
    else {
        ensure!(
            !name.contains("${{"),
            "conditional steps need a literal job name"
        );
        return Ok(BTreeSet::from([name.to_owned()]));
    };
    let mapping = matrix
        .as_mapping()
        .context("conditional steps need a static include matrix")?;
    // The generated non-native Nix build matrix has one literal axis. Actions
    // appends its value to the default build job name.
    if mapping.len() == 1
        && job.get("name").is_none()
        && id.as_str() == Some("build")
        && let Some(values) = matrix["installable"].as_sequence()
    {
        let names = values
            .iter()
            .map(|value| {
                let value = value
                    .as_str()
                    .filter(|value| !value.is_empty() && !value.contains("${{"))
                    .context("Nix build matrix needs nonempty literal installables")?;
                Ok(format!("{name} ({value})"))
            })
            .collect::<Result<BTreeSet<_>>>()?;
        ensure!(
            !names.is_empty() && names.len() == values.len(),
            "empty or colliding Nix build matrix"
        );
        return Ok(names);
    }
    let include = matrix["include"]
        .as_sequence()
        .context("conditional steps need a static include matrix")?;
    ensure!(
        mapping.len() == 1 && !include.is_empty(),
        "conditional steps need a nonempty include-only matrix"
    );
    let mut names = BTreeSet::new();
    for row in include {
        let row = row
            .as_mapping()
            .context("conditional steps need literal matrix rows")?;
        let concrete = if job.get("name").is_some() {
            expand_job_name(name, row)?
        } else {
            ensure!(
                row.len() == 2
                    && row
                        .get(serde_yaml::Value::String("system".into()))
                        .is_some()
                    && row
                        .get(serde_yaml::Value::String("runner".into()))
                        .is_some()
                    && row.values().all(|value| value
                        .as_str()
                        .is_some_and(|value| !value.is_empty() && !value.contains("${{"))),
                "conditional steps need literal native system/runner matrix rows"
            );
            let values = row
                .values()
                .map(|value| value.as_str().unwrap())
                .collect::<Vec<_>>();
            format!("{name} ({})", values.join(", "))
        };
        ensure!(
            names.insert(concrete),
            "conditional matrix job names collide"
        );
    }
    Ok(names)
}

fn push_steps(workflow: &serde_yaml::Value, default_branch: bool) -> Result<PushSteps> {
    let jobs = workflow["jobs"]
        .as_mapping()
        .context("missing workflow jobs")?;
    let mut expected = PushSteps::default();
    let conditional = |job: &serde_yaml::Value| {
        job["steps"]
            .as_sequence()
            .is_some_and(|steps| steps.iter().any(needs_binding))
    };
    if !jobs
        .values()
        .any(|job| conditional(job) || job.get("if").is_some())
    {
        return Ok(expected);
    }
    // Binding one job's steps needs the run's exact job inventory, so every
    // source job must then prove the names it reports.
    let mut inventory = BTreeSet::new();
    for (id, job) in jobs {
        let names = job_names(id, job)?;
        if conditional(job) {
            let steps = job["steps"]
                .as_sequence()
                .context("missing workflow steps")?;
            let mut outcomes = StepOutcomes::new();
            for (index, step) in steps.iter().enumerate() {
                let outcome = step_outcome(step, default_branch)?;
                let name = step["name"]
                    .as_str()
                    .filter(|name| !name.is_empty() && !name.contains("${{"))
                    .context("conditional workflow steps need literal names")?;
                // Step 1 is the runner's own job setup.
                outcomes.insert(index as u64 + 2, (name.into(), outcome));
            }
            for name in &names {
                expected.bound.insert(name.clone(), outcomes.clone());
            }
        }
        for name in names {
            ensure!(
                inventory.insert(name),
                "conditional matrix job names collide"
            );
        }
    }
    expected.jobs = Some(inventory);
    Ok(expected)
}

fn push_workflow(path: &str, file: &Value, branch: Option<&str>) -> Result<bool> {
    let yaml = workflow_source(path, file)?;
    let unfiltered = serde_yaml::Value::Null;
    let trigger = match yaml.get("on") {
        Some(serde_yaml::Value::String(event)) => (event == "push").then_some(&unfiltered),
        Some(serde_yaml::Value::Sequence(events)) => events
            .iter()
            .any(|e| e.as_str() == Some("push"))
            .then_some(&unfiltered),
        Some(serde_yaml::Value::Mapping(events)) => {
            events.get(serde_yaml::Value::String("push".into()))
        }
        _ => None,
    };
    if let (Some(trigger), Some(branch)) = (trigger, branch) {
        admit_branch(trigger, branch)?;
    }
    if let Some(trigger) = trigger {
        admit_concurrency(path, &yaml, trigger)?;
        let jobs = yaml
            .get("jobs")
            .and_then(serde_yaml::Value::as_mapping)
            .context("missing workflow jobs")?;
        ensure!(!jobs.is_empty(), "empty workflow job inventory");
        let mut gated = false;
        for (id, job) in jobs {
            if let Some(source) = job.get("if") {
                let needs = job
                    .get("needs")
                    .and_then(serde_yaml::Value::as_sequence)
                    .context(
                        "conditional jobs or steps require an adapter with job-outcome admission",
                    )?;
                ensure!(
                    needs.first().and_then(serde_yaml::Value::as_str) == Some("changes"),
                    "conditional job must first need changes"
                );
                let extras = needs[1..]
                    .iter()
                    .map(|need| need.as_str().context("invalid conditional job need"))
                    .collect::<Result<Vec<_>>>()?;
                // Consolidated ARC gates wait for the preceding job to finish,
                // not to succeed: keep collecting outcomes after a failure.
                let ordered_gate = yaml["concurrency"]["group"].as_str()
                    == Some(k8s_profile::K8S_CONCURRENCY_GROUP)
                    && id.as_str().is_some_and(|id| id.starts_with("gate-"))
                    && matches!(extras.as_slice(), [prior] if *prior == "test" || prior.starts_with("gate-"));
                let condition = crate::render::ci::docs_gate_condition(if ordered_gate {
                    &[]
                } else {
                    &extras
                });
                ensure!(
                    source.as_str() == Some(condition.as_str()),
                    "unsupported docs-only job condition in {path}; regenerate the workflow with this simit release"
                );
                gated = true;
            }
            ensure!(
                job.get("concurrency").is_none(),
                "job concurrency requires an adapter with cancellation-safe scheduling admission"
            );
            ensure!(
                job.get("uses").is_none(),
                "reusable workflow outcomes require a source-aware adapter"
            );
            let steps = job
                .get("steps")
                .and_then(serde_yaml::Value::as_sequence)
                .context("missing workflow steps")?;
            ensure!(!steps.is_empty(), "empty workflow step inventory");
            for node in std::iter::once(job).chain(steps) {
                ensure!(
                    node.get("continue-on-error")
                        .is_none_or(|value| value.as_bool() == Some(false)),
                    "workflow can mask failed job or step outcomes"
                );
            }
        }
        ensure!(
            !gated || crate::render::ci::is_generated_docs_gate(&yaml),
            "docs-only gate is not the generated classification job"
        );
        push_steps(&yaml, false)?;
    }
    Ok(trigger.is_some())
}

fn admit_concurrency(
    path: &str,
    workflow: &serde_yaml::Value,
    trigger: &serde_yaml::Value,
) -> Result<()> {
    let Some(concurrency) = workflow.get("concurrency") else {
        return Ok(());
    };
    let group = concurrency
        .get("group")
        .and_then(serde_yaml::Value::as_str)
        .context("workflow concurrency requires an explicit workflow/ref-isolated group")?;
    // Aggregate CI coalesces push and PR runs by source repository and branch.
    // Its literal prefix must be this workflow's path; tags must be excluded so
    // a same-named tag cannot cancel a qualification branch's original run.
    let aggregate = group
        == format!(
            "{path}-${{{{ github.event.pull_request.head.repo.full_name || github.repository }}}}-${{{{ github.event.pull_request.head.ref || github.ref_name }}}}"
        )
        && trigger.get("tags").is_none()
        && trigger
            .get("tags-ignore")
            .and_then(serde_yaml::Value::as_sequence)
            .is_some_and(|patterns| patterns.len() == 1 && patterns[0].as_str() == Some("**"));
    let prebuild = group
        == "${{ github.workflow_ref }}-${{ github.event_name }}-${{ github.event.pull_request.head.repo.full_name || github.repository }}-${{ github.head_ref || github.ref_name }}-prebuild";
    let k8s_profile_group = group == k8s_profile::K8S_CONCURRENCY_GROUP;
    // ponytail: prove only these path/ref-scoped forms (including generated CI).
    // Other expressions need a provider-native concurrency evaluator. Even
    // cancel-in-progress:false replaces pending runs in a shared group.
    ensure!(
        (aggregate
            || prebuild
            || k8s_profile_group
            || matches!(
                group,
                "${{ github.workflow_ref }}"
                    | "${{ github.workflow_ref }}-${{ github.ref }}"
                    | "${{ github.workflow_ref }}-${{ github.event_name }}-${{ github.head_ref || github.ref_name }}"
                    | "${{ github.workflow_ref }}-${{ github.event_name }}-${{ github.event.pull_request.head.repo.full_name || github.repository }}-${{ github.ref_type == 'tag' && github.ref || format('refs/heads/{0}', github.event.pull_request.head.ref || github.ref_name) }}"
            ))
            && concurrency
                .get("cancel-in-progress")
                .is_none_or(|value| {
                    value.as_bool().is_some()
                        || (k8s_profile_group
                            && value.as_str()
                                == Some(k8s_profile::K8S_CONCURRENCY_CANCEL_IN_PROGRESS))
                        || (prebuild
                            && matches!(
                                value.as_str(),
                                Some(
                                    "${{ !inputs.release && (github.event_name == 'push' || github.event_name == 'pull_request') }}"
                                        | "${{ github.event_name == 'push' || github.event_name == 'pull_request' }}"
                                )
                            ))
                }),
        "workflow concurrency is not provably isolated by workflow path and qualification ref"
    );
    Ok(())
}

pub(super) fn is_workflow_path(path: &str) -> bool {
    std::path::Path::new(path).parent() == Some(std::path::Path::new(".github/workflows"))
        && path
            .rsplit_once('.')
            .is_some_and(|(_, ext)| matches!(ext, "yaml" | "yml"))
}

fn requested_workflows(
    paths: &[String],
    branch: Option<&str>,
    mut source: impl FnMut(&str) -> Result<Value>,
) -> Result<BTreeSet<String>> {
    let mut workflows = BTreeSet::new();
    let mut identities = BTreeSet::new();
    for path in paths {
        if is_workflow_path(path) && push_workflow(path, &source(path)?, branch)? {
            ensure!(
                identities.insert(path.to_ascii_lowercase()),
                "workflow paths collide in case-insensitive concurrency groups"
            );
            workflows.insert(path.clone());
        }
    }
    Ok(workflows)
}

/// Package-scoped workspace CI names each member's job `MEMBER / JOB`. A
/// required `JOB` is then produced by every member workflow; qualification
/// already requires each owned workflow's original run to succeed in full.
fn unscoped_check(name: &str) -> Option<&str> {
    name.rsplit_once(" / ").map(|(_, job)| job)
}

pub(super) fn admit_workflows(request: &AdapterRequest) -> Result<BTreeSet<String>> {
    let plan = request.plan.as_ref().context("missing admission plan")?;
    let paths = requested_workflows(&request.workflows, request.branch.as_deref(), |path| {
        let file = plan
            .files
            .iter()
            .find(|file| file.relative_path == std::path::Path::new(path))
            .context("workflow is absent from candidate plan")?;
        Ok(
            serde_json::json!({"path": path, "type": "file", "encoding": "base64", "content": base64::engine::general_purpose::STANDARD.encode(&file.content)}),
        )
    })?;
    ensure!(
        !paths.is_empty(),
        "candidate has no owned push workflow for qualification"
    );
    let mut names = BTreeSet::new();
    for file in &plan.files {
        if !paths.contains(
            file.relative_path
                .to_str()
                .context("non-UTF-8 workflow path")?,
        ) {
            continue;
        }
        let yaml: serde_yaml::Value = serde_yaml::from_str(&file.content)?;
        let jobs = yaml["jobs"].as_mapping().context("missing workflow jobs")?;
        for (id, job) in jobs {
            if job.get("if").is_some() {
                ensure!(
                    request
                        .changed_paths
                        .as_deref()
                        .is_some_and(crate::render::ci::docs_gate_selects_code),
                    "candidate change does not prove the generated docs-only gate selects code"
                );
                for name in job_names(id, job)? {
                    names.extend(unscoped_check(&name).map(str::to_owned));
                    names.insert(name);
                }
                continue;
            }
            // Matrix expansion and expression-derived names need a source-aware
            // adapter. A literal non-matrix name is the exact Actions context.
            if job.get("strategy").and_then(|s| s.get("matrix")).is_some() {
                continue;
            }
            if let Some(name) = job.get("name").unwrap_or(id).as_str()
                && !name.contains("${{")
            {
                names.extend(unscoped_check(name).map(str::to_owned));
                names.insert(name.to_owned());
            }
        }
    }
    for check in &request.required_checks {
        ensure!(
            names.contains(&check.name),
            "required check {} is not provably produced by an owned push workflow; external or dynamic contexts require a supporting adapter",
            check.name
        );
    }
    Ok(paths)
}

/// Returns the registered workflow paths.
fn admit_workflow_states(paths: &BTreeSet<String>, inventory: &Value) -> Result<BTreeSet<String>> {
    let entries = inventory["workflows"]
        .as_array()
        .context("missing workflow inventory")?;
    ensure!(
        inventory["total_count"].as_u64() == Some(entries.len() as u64),
        "incomplete workflow inventory"
    );
    let mut ids = BTreeSet::new();
    let mut registered = BTreeSet::new();
    for workflow in entries {
        let path = text(workflow, "/path")?;
        let state = text(workflow, "/state")?;
        ensure!(
            ids.insert(number(workflow, "/id")?) && registered.insert(path.clone()),
            "duplicate workflow inventory"
        );
        if paths.contains(&path) {
            ensure!(
                state == "active",
                "owned workflow {path} is not active ({state})"
            );
        }
    }
    // An absent path in a complete inventory can be introduced by this candidate.
    // Qualification still requires its genuine registered original push run.
    Ok(registered)
}

/// A qualification workflow the registry has never seen (for example after a
/// provider migration) can only run when Actions is enabled for all actions,
/// every job targets a hosted or registered runner, and every secret and
/// variable it references exists.
fn admit_new_workflows(
    request: &AdapterRequest,
    paths: &BTreeSet<String>,
    endpoint: &str,
    get: &impl Fn(&str) -> Result<Value>,
) -> Result<()> {
    if paths.is_empty() {
        return Ok(());
    }
    let permissions = get(&format!("{endpoint}/actions/permissions"))?;
    ensure!(
        permissions["enabled"] == true && permissions["allowed_actions"] == "all",
        "new workflows need GitHub Actions enabled with all actions allowed"
    );
    let runners = list(&format!("{endpoint}/actions/runners"), "runners", get)?;
    // GitHub schedules a job on one runner carrying every requested label.
    let registered = runners["runners"]
        .as_array()
        .context("missing runner inventory")?
        .iter()
        .map(|runner| {
            runner["labels"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|label| label["name"].as_str())
                .map(str::to_ascii_lowercase)
                .collect::<BTreeSet<_>>()
        })
        .collect::<Vec<_>>();
    let secrets = {
        let inventory = list(&format!("{endpoint}/actions/secrets"), "secrets", get)?;
        inventory["secrets"]
            .as_array()
            .context("missing secrets inventory")?
            .iter()
            .filter_map(|entry| entry["name"].as_str())
            .map(str::to_owned)
            .collect::<BTreeSet<_>>()
    };
    let variable_values = {
        let inventory = list(&format!("{endpoint}/actions/variables"), "variables", get)?;
        inventory["variables"]
            .as_array()
            .context("missing variables inventory")?
            .iter()
            .filter_map(|entry| {
                let name = entry["name"].as_str()?;
                let value = entry["value"].as_str().unwrap_or("");
                Some((name.to_owned(), value.to_owned()))
            })
            .collect::<BTreeMap<_, _>>()
    };
    let variable_names: BTreeSet<String> = variable_values.keys().cloned().collect();
    let defined = [("secrets.", secrets), ("vars.", variable_names)];
    let plan = request.plan.as_ref().context("missing admission plan")?;
    let mut missing = BTreeSet::new();
    for file in &plan.files {
        let path = file
            .relative_path
            .to_str()
            .context("non-UTF-8 workflow path")?;
        if !paths.contains(path) {
            continue;
        }
        let workflow: serde_yaml::Value = serde_yaml::from_str(&file.content)?;
        for job in workflow["jobs"]
            .as_mapping()
            .context("missing workflow jobs")?
            .values()
        {
            for labels in runner_labels(job, &variable_values)? {
                let wanted = labels
                    .iter()
                    .map(|label| label.to_ascii_lowercase())
                    .collect::<BTreeSet<_>>();
                ensure!(
                    matches!(labels.as_slice(), [label] if hosted_label(label))
                        || registered.iter().any(|runner| wanted.is_subset(runner)),
                    "new workflow {path} runs on {labels:?}, which is neither a hosted label nor the labels of one registered runner"
                );
            }
        }
        for (prefix, names) in &defined {
            for name in references(&file.content, prefix)? {
                let optional_k8s_toggle =
                    *prefix == "vars." && k8s_profile::is_k8s_catalog_enable_var(name);
                if name != "GITHUB_TOKEN" && !optional_k8s_toggle && !names.contains(name) {
                    missing.insert(format!("{prefix}{name}"));
                }
            }
        }
    }
    ensure!(
        missing.is_empty(),
        "new workflows reference undefined {}",
        missing.into_iter().collect::<Vec<_>>().join(", ")
    );
    Ok(())
}

/// The literal label sets a job can request, one per static matrix value when
/// `runs-on` is a `${{ matrix.KEY }}` indirection.
fn runner_labels(
    job: &serde_yaml::Value,
    variable_values: &BTreeMap<String, String>,
) -> Result<Vec<Vec<String>>> {
    let runs_on = &job["runs-on"];
    let values = match runs_on
        .as_str()
        .and_then(|value| value.strip_prefix("${{"))
        .and_then(|value| value.strip_suffix("}}"))
        .and_then(|value| value.trim().strip_prefix("matrix."))
    {
        Some(key) => {
            let matrix = &job["strategy"]["matrix"];
            matrix["include"]
                .as_sequence()
                .into_iter()
                .flatten()
                .map(|row| row[key].clone())
                .chain(matrix[key].as_sequence().into_iter().flatten().cloned())
                .collect()
        }
        None => vec![runs_on.clone()],
    };
    let mut sets = Vec::new();
    for value in values {
        let mut expanded: Vec<Vec<String>> = Vec::new();
        match value {
            serde_yaml::Value::String(label) => {
                if let Some((fallback, specs)) = k8s_profile::parse_k8s_runs_on_specs(&label) {
                    expanded.push(vec![fallback.to_owned()]);
                    for spec in specs {
                        if variable_values
                            .get(spec.enable_var)
                            .is_some_and(|v| v == "true")
                        {
                            expanded.push(vec![spec.label.to_owned()]);
                        }
                    }
                } else {
                    expanded.push(vec![label]);
                }
            }
            serde_yaml::Value::Sequence(items) => {
                let labels = items
                    .iter()
                    .map(|item| item.as_str().map(str::to_owned))
                    .collect::<Option<Vec<_>>>()
                    .context("runs-on needs literal labels")?;
                expanded.push(labels);
            }
            _ => anyhow::bail!("runs-on needs literal labels"),
        }
        for labels in expanded {
            ensure!(
                !labels.is_empty() && labels.iter().all(|label| !label.contains("${{")),
                "runs-on needs literal labels"
            );
            sets.push(labels);
        }
    }
    ensure!(!sets.is_empty(), "runs-on needs literal labels");
    Ok(sets)
}

/// A GitHub-hosted runner image label such as `ubuntu-24.04`, `macos-latest`,
/// `ubuntu-24.04-arm` or `windows-11-arm`.
// ponytail: shape check of the published naming scheme; larger hosted runners
// with custom names must be registered labels until an API lists them.
fn hosted_label(label: &str) -> bool {
    let mut parts = label.split('-');
    let (Some(os), Some(version)) = (parts.next(), parts.next()) else {
        return false;
    };
    let suffix = parts.next();
    matches!(os, "ubuntu" | "macos" | "windows")
        && (version == "latest"
            || (!version.is_empty()
                && version
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || byte == b'.')))
        && suffix.is_none_or(|suffix| matches!(suffix, "arm" | "intel" | "large" | "xlarge"))
        && parts.next().is_none()
}

/// Names referenced as `PREFIX.NAME` or `PREFIX['NAME']`, such as
/// `secrets.ATTIC_TOKEN`. A bracket key that is not a static string fails closed.
fn references<'a>(content: &'a str, prefix: &str) -> Result<BTreeSet<&'a str>> {
    let word = |ch: char| ch.is_ascii_alphanumeric() || ch == '_';
    let base = prefix.trim_end_matches('.');
    let mut names = BTreeSet::new();
    for (start, found) in content
        .match_indices(base)
        .filter(|(start, _)| {
            content[..*start]
                .chars()
                .next_back()
                .is_none_or(|ch| !word(ch) && ch != '.')
        })
        .map(|(start, found)| (start, found.len()))
    {
        let rest = &content[start + found..];
        if let Some(rest) = rest.strip_prefix('.') {
            let name = &rest[..rest.find(|ch| !word(ch)).unwrap_or(rest.len())];
            if !name.is_empty() {
                names.insert(name);
            }
        } else if let Some(rest) = rest.strip_prefix('[') {
            let key = rest
                .trim_start()
                .strip_prefix('\'')
                .and_then(|rest| rest.split_once('\''))
                .filter(|(_, tail)| tail.trim_start().starts_with(']'))
                .map(|(key, _)| key);
            let Some(key) = key.filter(|key| !key.is_empty()) else {
                anyhow::bail!("workflow uses a dynamic {base}[...] key, which cannot be checked");
            };
            names.insert(key);
        }
    }
    Ok(names)
}

fn admit_signatures(signatures: &Value) -> Result<()> {
    ensure!(
        signatures["enabled"].as_bool() == Some(false),
        "signature-required branches need an adapter that proves forge-accepted candidate signatures"
    );
    Ok(())
}

fn generator_workflow_paths(
    runs: &[Value],
    branch: &str,
    mut required: impl FnMut(&Value) -> Result<bool>,
) -> Result<BTreeSet<String>> {
    let mut paths = BTreeSet::new();
    for run in runs.iter().filter(|run| run["head_branch"] == branch) {
        if required(run)? {
            paths.insert(text(run, "/path")?);
        }
    }
    Ok(paths)
}

fn admit_rules(
    endpoint: &str,
    branch: &str,
    mut get: impl FnMut(&str) -> Result<Value>,
) -> Result<()> {
    let rules = get(&format!("{endpoint}/rules/branches/{}", encoded(branch)))?;
    ensure!(
        rules.as_array().context("missing branch rules")?.is_empty(),
        "active rulesets require an adapter with ruleset-transition support"
    );
    Ok(())
}

fn protection_requirements(protection: &Value, authority: u64) -> Result<Vec<Requirement>> {
    ensure!(
        protection["restrictions"].is_null(),
        "push-restricted target requires an adapter that binds the Git transport actor"
    );
    ensure!(
        protection
            .pointer("/lock_branch/enabled")
            .is_none_or(|value| value.as_bool() == Some(false)),
        "target branch is locked; direct updater landing is unsupported"
    );
    let status = &protection["required_status_checks"];
    if status.is_null() {
        return Ok(vec![]);
    }
    let contexts = status["contexts"]
        .as_array()
        .context("missing required contexts")?;
    let checks = status["checks"]
        .as_array()
        .context("required context authorities are unavailable")?;
    let mut requirements = Vec::new();
    for check in checks {
        ensure!(
            check["app_id"].as_u64() == Some(authority),
            "external or unbound required checks need an adapter with external-check qualification support"
        );
        let name = text(check, "/context")?;
        ensure!(
            contexts.iter().any(|context| context == &name),
            "required check inventory differs from contexts"
        );
        requirements.push(Requirement {
            name,
            authority: authority.to_string(),
        });
    }
    ensure!(
        contexts
            .iter()
            .all(|name| requirements.iter().any(|r| name == &r.name)),
        "required context lacks application binding"
    );
    Ok(requirements)
}

/// A pull-request target tolerates only the approving-review requirement.
fn admit_classic_rules(
    branch: &str,
    pull_request: bool,
    mut page: impl FnMut(Option<&str>) -> Result<Value>,
) -> Result<()> {
    let mut cursor = None;
    let mut total = None;
    let mut seen = BTreeSet::new();
    for _ in 0..20 {
        let response = page(cursor.as_deref())?;
        ensure!(
            response["errors"].is_null(),
            "classic protection inventory has GraphQL errors"
        );
        let rules = response
            .pointer("/data/repository/branchProtectionRules")
            .context("missing classic protection inventory")?;
        let count = number(rules, "/totalCount")?;
        ensure!(
            total.is_none_or(|previous| previous == count),
            "classic protection inventory changed during pagination"
        );
        total = Some(count);
        let nodes = rules["nodes"]
            .as_array()
            .context("missing classic protection rules")?;
        ensure!(nodes.len() <= 100, "oversized classic protection page");
        for rule in nodes {
            ensure!(
                seen.insert(text(rule, "/id")?),
                "duplicate classic protection rule"
            );
            let pattern = text(rule, "/pattern")?;
            let pushes = rule["restrictsPushes"]
                .as_bool()
                .context("missing classic push restriction")?;
            let creations = rule["blocksCreations"]
                .as_bool()
                .context("missing classic creation restriction")?;
            let signatures = rule["requiresCommitSignatures"]
                .as_bool()
                .context("missing classic signature protection")?;
            let reviews = rule["requiresApprovingReviews"]
                .as_bool()
                .context("missing classic pull-request protection")?;
            if pushes || creations || signatures || (reviews && !pull_request) {
                // ponytail: reject any matching restricted rule, irrespective
                // of bypasses/priority, until an adapter binds the Git actor.
                ensure!(
                    !branch_pattern(&pattern, branch)?,
                    "restricted classic protection covers qualification branch {branch}"
                );
            }
        }
        let more = rules
            .pointer("/pageInfo/hasNextPage")
            .and_then(Value::as_bool)
            .context("missing classic protection pagination")?;
        if !more {
            ensure!(
                count == seen.len() as u64,
                "incomplete classic protection inventory"
            );
            return Ok(());
        }
        let next = text(rules, "/pageInfo/endCursor")?;
        ensure!(
            !nodes.is_empty() && !next.is_empty() && cursor.as_ref() != Some(&next),
            "classic protection pagination did not advance"
        );
        cursor = Some(next);
    }
    anyhow::bail!("classic protection exceeds adapter pagination ceiling")
}

pub(super) fn execute(request: &AdapterRequest) -> Result<AdapterResponse> {
    request.validate()?;
    let api = Api::with(
        &request.api_url,
        request.credential_file.as_deref(),
        "application/vnd.github+json",
    )?;
    execute_with(
        request,
        |path| api.get(path),
        |repository, branch, pull_request| api.admit_classic(repository, branch, pull_request),
        |method, path, body| api.write(method, path, body),
    )
}

fn execute_with(
    request: &AdapterRequest,
    get: impl Fn(&str) -> Result<Value>,
    classic: impl Fn(&str, &str, bool) -> Result<()>,
    send: impl Fn(&str, &str, &Value) -> Result<Value>,
) -> Result<AdapterResponse> {
    request.validate()?;
    ensure!(
        request.ci_credential_file.is_none(),
        "GitHub Actions checks use the forge credential; a separate CI credential is unsupported"
    );
    let pull_request = request.landing.as_deref() == Some("pull-request");
    let authority: u64 = request
        .authority
        .parse()
        .context("GitHub check authority must be a numeric application ID")?;
    ensure!(
        request
            .required_checks
            .iter()
            .all(|r| r.authority == authority.to_string()),
        "external required checks need a supporting adapter"
    );
    let (_, repository) = request
        .coordinate
        .split_once('/')
        .context("missing repository")?;
    ensure!(
        repository.split('/').count() == 2,
        "GitHub adapter requires owner/repository identity"
    );
    let endpoint = format!("repos/{repository}");
    let repo = get(&endpoint)?;
    ensure!(
        repo["full_name"] == repository && repo["archived"] == false && repo["disabled"] == false,
        "repository renamed, archived or disabled"
    );
    let id = number(&repo, "/id")?;
    let default_branch = text(&repo, "/default_branch")?;
    let branch = request.branch.as_deref().unwrap_or(&default_branch);
    if matches!(request.operation.as_str(), "inspect" | "admit") {
        // Rules can govern a maintenance ref before it exists. Query that exact
        // name without requiring a branch object or substituting the default.
        admit_rules(&endpoint, branch, |path| list(path, "", &get))?;
        if request.operation == "admit" {
            // Validation binds pull-request admission to the target branch.
            classic(repository, branch, pull_request)?;
        }
    }
    let info = if matches!(request.operation.as_str(), "inspect" | "qualify") {
        get(&format!("{endpoint}/branches/{}", encoded(branch)))?
    } else {
        Value::Null
    };
    let revision = if request.operation == "inspect" {
        text(&info, "/commit/sha")?
    } else {
        request
            .revision
            .clone()
            .context("qualification needs exact revision")?
    };
    let mut requirements = Vec::new();
    let policy = if request.operation == "inspect" {
        let protected = info["protected"]
            .as_bool()
            .context("missing branch protection state")?;
        let protection = if protected {
            get(&format!(
                "{endpoint}/branches/{}/protection",
                encoded(branch)
            ))?
        } else {
            Value::Null
        };
        ensure!(
            protection["required_pull_request_reviews"].is_null() || pull_request,
            "repository requires pull requests; direct updater landing is unsupported"
        );
        requirements = protection_requirements(&protection, authority)?;
        let signatures = if protected {
            get(&format!(
                "{endpoint}/branches/{}/protection/required_signatures",
                encoded(branch)
            ))?
        } else {
            serde_json::json!({"enabled":false})
        };
        admit_signatures(&signatures)?;
        serde_json::json!({"protection":protection,"signatures":signatures})
    } else {
        Value::Null
    };
    let mut response = AdapterResponse {
        schema_version: request.schema_version,
        coordinate: request.coordinate.clone(),
        repository_id: id.to_string(),
        default_branch: default_branch.clone(),
        revision: revision.clone(),
        remote: text(&repo, "/clone_url")?,
        policy_digest: crate::review::canonical_digest(&policy)?,
        requirements,
        status: "success".into(),
        checks: vec![],
        change: None,
    };
    if request.operation == "inspect" {
        return Ok(response);
    }
    if matches!(request.operation.as_str(), "propose" | "merge" | "close") {
        let (status, change) = pull(request, &endpoint, &repo, &get, &send)?;
        response.status = status.into();
        response.change = change;
        response.validate(request)?;
        return Ok(response);
    }
    if request.operation == "admit" {
        let paths = admit_workflows(request)?;
        let registered = admit_workflow_states(
            &paths,
            &list(&format!("{endpoint}/actions/workflows"), "workflows", &get)?,
        )?;
        let introduced = paths.difference(&registered).cloned().collect();
        admit_new_workflows(request, &introduced, &endpoint, &get)?;
        response.checks.push(Check {
            name: "admission".into(),
            authority: request.authority.clone(),
            revision,
            run: crate::review::canonical_digest(request)?,
            attempt: 1,
            status: "success".into(),
        });
        response.validate(request)?;
        return Ok(response);
    }
    // Only original push runs can qualify the exact candidate/default-branch bytes.
    let query = format!(
        "{endpoint}/actions/runs?head_sha={revision}&event=push&branch={}",
        encoded(branch)
    );
    let runs = list(&query, "workflow_runs", &get)?;
    let runs = runs["workflow_runs"]
        .as_array()
        .context("missing workflow runs")?;
    let mut generator_jobs = BTreeMap::new();
    let mut sources: BTreeMap<String, Value> = BTreeMap::new();
    let mut source = |path: &str| -> Result<Value> {
        if let Some(file) = sources.get(path) {
            return Ok(file.clone());
        }
        let encoded_path = path.split('/').map(encoded).collect::<Vec<_>>().join("/");
        let file = get(&format!(
            "{endpoint}/contents/{encoded_path}?ref={revision}"
        ))?;
        sources.insert(path.to_owned(), file.clone());
        Ok(file)
    };
    let paths = if request.workflows.is_empty() {
        generator_workflow_paths(runs, branch, |run| {
            let run_id = number(run, "/id")?;
            let jobs = list(
                &format!("{endpoint}/actions/runs/{run_id}/attempts/1/jobs"),
                "jobs",
                &get,
            )?;
            let job_entries = jobs["jobs"].as_array().context("missing job inventory")?;
            let suite = get(&format!(
                "{endpoint}/check-suites/{}",
                number(run, "/check_suite_id")?
            ))?;
            let required = request.required_checks.iter().any(|requirement| {
                suite["app"]["id"]
                    .as_u64()
                    .is_some_and(|id| id.to_string() == requirement.authority)
                    && job_entries
                        .iter()
                        .any(|job| job["name"] == requirement.name)
            });
            generator_jobs.insert(run_id, (jobs, suite));
            Ok(required)
        })?
    } else {
        requested_workflows(&request.workflows, Some(branch), &mut source)?
    };
    if paths.is_empty() {
        response.status = "pending".into();
        return Ok(response);
    }
    admit_workflow_states(
        &paths,
        &list(&format!("{endpoint}/actions/workflows"), "workflows", &get)?,
    )?;
    for path in paths {
        ensure!(
            path.starts_with(".github/workflows/")
                && path
                    .rsplit_once('.')
                    .is_some_and(|(_, ext)| matches!(ext, "yaml" | "yml")),
            "GitHub adapter cannot qualify this workflow format"
        );
        let file = source(&path)?;
        if request.workflows.is_empty() {
            ensure!(
                push_workflow(&path, &file, Some(branch))?,
                "generator qualification requires a push workflow"
            );
        }
        let expected = push_steps(
            &workflow_source(&path, &file)?,
            branch.eq_ignore_ascii_case(&default_branch),
        )?;
        ensure!(
            expected.bound.is_empty()
                || (branch.is_ascii() && default_branch.is_ascii())
                || branch == default_branch,
            "conditional push qualification needs a provable branch-name comparison"
        );
        let matching = runs
            .iter()
            .filter(|r| r["path"] == path && r["head_branch"] == branch)
            .collect::<Vec<_>>();
        ensure!(
            matching.len() <= 1,
            "ambiguous original runs for candidate workflow"
        );
        let Some(run) = matching.first() else {
            response.status = "pending".into();
            continue;
        };
        let run_id = number(run, "/id")?;
        let (jobs, suite) = if let Some(evidence) = generator_jobs.remove(&run_id) {
            evidence
        } else {
            (
                list(
                    &format!("{endpoint}/actions/runs/{run_id}/attempts/1/jobs"),
                    "jobs",
                    &get,
                )?,
                get(&format!(
                    "{endpoint}/check-suites/{}",
                    number(run, "/check_suite_id")?
                ))?,
            )
        };
        if !admit_run(
            (id, authority),
            (&revision, Some(branch), &path),
            run,
            &jobs,
            &suite,
            &expected,
        )? {
            response.status = "pending".into();
            continue;
        }
        record_checks(
            &mut response,
            jobs["jobs"].as_array().context("missing job inventory")?,
            authority,
            run_id,
        )?;
    }
    // Absence of an enrolled required context is pending, never implicit success.
    if request.required_checks.iter().any(|r| {
        !response
            .checks
            .iter()
            .any(|c| c.name == r.name && c.authority == r.authority)
    }) {
        response.status = "pending".into();
    }
    response.validate(request)?;
    Ok(response)
}

/// Proposes, merges or closes the maintenance branch's pull request. Merges
/// are guarded on the exact qualified head; the updater never approves.
fn pull(
    request: &AdapterRequest,
    endpoint: &str,
    repo: &Value,
    get: &impl Fn(&str) -> Result<Value>,
    send: &impl Fn(&str, &str, &Value) -> Result<Value>,
) -> Result<(&'static str, Option<Change>)> {
    let (Some(branch), Some(target), Some(revision)) = (
        request.branch.as_deref(),
        request.target.as_deref(),
        request.revision.as_deref(),
    ) else {
        anyhow::bail!("pull-request operations need the candidate, its branch and target")
    };
    let full_name = text(repo, "/full_name")?;
    let owner = full_name.split('/').next().unwrap_or_default();
    let mut pull = if let Some(number) = &request.change {
        get(&format!("{endpoint}/pulls/{}", encoded(number)))?
    } else {
        // Closing finds the branch's request whatever it targets, since
        // policy may have retargeted the repository since it was proposed.
        let base = if request.operation == "close" {
            String::new()
        } else {
            format!("&base={}", encoded(target))
        };
        let found = list(
            &format!(
                "{endpoint}/pulls?state=all&head={}{base}",
                encoded(&format!("{owner}:{branch}"))
            ),
            "",
            get,
        )?;
        // Unmerged closed requests are history; a regenerated candidate may
        // reuse their branch name and needs a new request.
        let found = found
            .as_array()
            .context("missing pull requests")?
            .iter()
            .filter(|pull| pull["state"] != "closed" || !pull["merged_at"].is_null())
            .collect::<Vec<_>>();
        ensure!(
            found.len() <= 1,
            "ambiguous pull requests for the maintenance branch"
        );
        match (found.first(), request.operation.as_str()) {
            (Some(pull), _) => (*pull).clone(),
            (None, "close") => return Ok(("success", None)),
            (None, _) => send(
                "POST",
                &format!("{endpoint}/pulls"),
                &serde_json::json!({
                    "title": format!("ci: adopt qualified simit candidate {}", &revision[..12]),
                    "head": branch, "base": target,
                    "body": "Opened by `simit projects update`. It merges this exact head after qualification.",
                }),
            )?,
        }
    };
    let id = &repo["id"];
    // Closing retires our maintenance branch's change even if policy retargeted.
    ensure!(
        pull["head"]["ref"] == branch
            && pull["head"]["repo"]["id"] == *id
            && (request.operation == "close" || pull["base"]["ref"] == target)
            && pull["base"]["repo"]["id"] == *id,
        "pull request differs from the maintenance branch and target"
    );
    let number = number(&pull, "/number")?;
    let mut state = if pull["merged_at"].is_null() {
        match pull["state"].as_str() {
            Some("open") => "open",
            Some("closed") => "closed",
            _ => anyhow::bail!("unknown pull request state"),
        }
    } else {
        "merged"
    };
    let mut merge_commit = (state == "merged")
        .then(|| text(&pull, "/merge_commit_sha"))
        .transpose()?;
    match (request.operation.as_str(), state) {
        ("merge", "open") => {
            ensure!(
                pull["head"]["sha"] == revision,
                "pull request head differs from the qualified candidate"
            );
            // The merge `sha` pins only the head. Merge onto the candidate's
            // own source, so the landed commit can be adopted; a moved target
            // stays pending until the engine closes and regenerates it.
            // ponytail: GitHub has no base guard, so a push between this read
            // and the merge still lands; adoption then fails closed.
            let parents = get(&format!("{endpoint}/commits/{revision}"))?["parents"].clone();
            let parents = parents.as_array().context("missing candidate parents")?;
            ensure!(parents.len() == 1, "candidate must have one parent");
            let base = get(&format!("{endpoint}/branches/{}", encoded(target)))?;
            let moved = base["commit"]["sha"] != parents[0]["sha"];
            match text(&pull, "/mergeable_state")?.as_str() {
                _ if moved => {}
                "clean" | "unstable" | "has_hooks" => {
                    // Linear history forbids merge commits on the target.
                    // Reading protection needs admin access; a token without
                    // it assumes no rule rather than failing every merge.
                    let linear = base["protected"] == true
                        && get(&format!(
                            "{endpoint}/branches/{}/protection",
                            encoded(target)
                        ))
                        .is_ok_and(|p| {
                            p.pointer("/required_linear_history/enabled")
                                == Some(&Value::Bool(true))
                        });
                    let method = [
                        ("merge", "allow_merge_commit"),
                        ("squash", "allow_squash_merge"),
                        ("rebase", "allow_rebase_merge"),
                    ]
                    .into_iter()
                    .find(|(method, allowed)| {
                        repo[allowed] == true && !(linear && *method == "merge")
                    })
                    .context("repository allows no pull request merge method")?
                    .0;
                    let merged = send(
                        "PUT",
                        &format!("{endpoint}/pulls/{number}/merge"),
                        &serde_json::json!({"sha": revision, "merge_method": method}),
                    )?;
                    ensure!(
                        merged["merged"] == true,
                        "GitHub did not merge the pull request"
                    );
                    state = "merged";
                    merge_commit = Some(text(&merged, "/sha")?);
                }
                // Approvals, required checks, staleness and GitHub's own
                // mergeability computation can all resolve without the updater.
                "blocked" | "behind" | "unknown" | "draft" => {}
                "dirty" => anyhow::bail!("pull request conflicts with its target"),
                other => anyhow::bail!("unsupported pull request mergeable state {other}"),
            }
        }
        ("close", "open") => {
            pull = send(
                "PATCH",
                &format!("{endpoint}/pulls/{number}"),
                &serde_json::json!({"state": "closed"}),
            )?;
            ensure!(
                pull["state"] == "closed",
                "GitHub did not close the pull request"
            );
            state = "closed";
        }
        _ => {}
    }
    let status = if request.operation == "merge" && state == "open" {
        "pending"
    } else {
        "success"
    };
    Ok((
        status,
        Some(Change {
            id: number.to_string(),
            state: state.into(),
            head: text(&pull, "/head/sha")?,
            base: text(&pull, "/base/ref")?,
            merge_commit,
        }),
    ))
}

fn record_checks(
    response: &mut AdapterResponse,
    jobs: &[Value],
    authority: u64,
    run_id: u64,
) -> Result<()> {
    for job in jobs {
        let name = text(job, "/name")?;
        for name in unscoped_check(&name).into_iter().chain([name.as_str()]) {
            response.checks.push(Check {
                name: name.to_owned(),
                authority: authority.to_string(),
                revision: response.revision.clone(),
                run: run_id.to_string(),
                attempt: 1,
                status: "success".into(),
            });
        }
    }
    let mut seen = BTreeSet::new();
    response
        .checks
        .retain(|check| seen.insert((check.name.clone(), check.authority.clone())));
    Ok(())
}

fn admit_run(
    (repository_id, authority): (u64, u64),
    (revision, branch, workflow): (&str, Option<&str>, &str),
    run: &Value,
    completed_jobs: &Value,
    suite: &Value,
    expected: &PushSteps,
) -> Result<bool> {
    ensure!(
        run["repository"]["id"] == repository_id
            && run["head_repository"]["id"] == repository_id
            && run["head_sha"] == revision
            && run["path"] == workflow
            && run["event"] == "push"
            && run["run_attempt"] == 1,
        "untrusted workflow source/identity/attempt/event"
    );
    if let Some(branch) = branch {
        ensure!(
            run["head_branch"] == branch,
            "workflow branch differs from candidate"
        );
    }
    ensure!(
        suite["id"] == run["check_suite_id"]
            && suite["app"]["id"] == authority
            && suite["head_sha"] == revision,
        "workflow application or suite mismatch"
    );
    if run["status"] != "completed" {
        return Ok(false);
    }
    ensure!(run["conclusion"] == "success", "workflow did not succeed");
    let jobs = completed_jobs["jobs"].as_array().context("missing jobs")?;
    ensure!(
        !jobs.is_empty() && completed_jobs["total_count"].as_u64() == Some(jobs.len() as u64),
        "incomplete job inventory"
    );
    ensure!(
        expected
            .jobs
            .as_ref()
            .is_none_or(|names| names.len() == jobs.len()),
        "incomplete source matrix job inventory"
    );
    let mut job_names = expected.jobs.clone();
    let mut seen = BTreeSet::new();
    for job in jobs {
        ensure!(
            job_names
                .as_mut()
                .is_none_or(|names| job["name"].as_str().is_some_and(|name| names.remove(name))),
            "missing, duplicate or mismatched source job name"
        );
        ensure!(
            job["run_id"] == run["id"]
                && job["run_attempt"] == 1
                && job["head_sha"] == revision
                && job["status"] == "completed"
                && seen.insert(number(job, "/id")?),
            "job is missing, duplicated, rerun or non-success"
        );
        ensure!(
            job["conclusion"] == "success",
            "job is missing, duplicated, rerun or non-success"
        );
        let steps = job["steps"].as_array().context("missing step inventory")?;
        ensure!(!steps.is_empty(), "job has an empty step inventory");
        let bound = job["name"]
            .as_str()
            .and_then(|name| expected.bound.get(name));
        let mut outcomes = bound.cloned().unwrap_or_default();
        let mut step_numbers = BTreeSet::new();
        for step in steps {
            ensure!(
                bound.is_none()
                    || step["number"]
                        .as_u64()
                        .is_some_and(|number| step_numbers.insert(number)),
                "missing or duplicate source-bound step number"
            );
            let outcome = if let Some((name, outcome)) = step["number"]
                .as_u64()
                .and_then(|number| outcomes.remove(&number))
            {
                ensure!(
                    step["name"] == name,
                    "conditional step source identity mismatch"
                );
                outcome
            } else {
                StepOutcome::Success
            };
            ensure!(
                step["status"] == "completed" && outcome.admits(&step["conclusion"]),
                "job has an unproved step outcome"
            );
        }
        ensure!(
            outcomes.is_empty(),
            "job is missing source-bound conditional steps"
        );
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::CrowCiConfig;
    use serde_json::json;

    fn refuse(method: &str, path: &str, _: &Value) -> Result<Value> {
        anyhow::bail!("unexpected replay write {method} {path}")
    }

    #[test]
    fn always_steps_and_member_scoped_checks_need_no_source_binding() {
        // Generated nix-builds: a templated step name beside an `always()` upload.
        let workflow: serde_yaml::Value = serde_yaml::from_str(
            "jobs:\n  build:\n    strategy:\n      matrix:\n        installable: [a, b]\n    steps:\n      - name: Build ${{ matrix.installable }}\n        run: nix build\n      - name: Upload\n        if: always()\n        run: upload\n",
        )
        .unwrap();
        let steps = push_steps(&workflow, false).unwrap();
        assert_eq!(steps.bound.len(), 0);
        assert!(steps.jobs.is_none());
        // Any other predicate is still bound or refused.
        let guarded: serde_yaml::Value =
            serde_yaml::from_str("jobs:\n  build:\n    steps:\n      - name: Test\n        if: ${{ vars.SKIP != '' }}\n        run: test\n")
                .unwrap();
        assert!(push_steps(&guarded, false).is_err());
        assert_eq!(unscoped_check("tartan-ui-core / test"), Some("test"));
        assert_eq!(unscoped_check("test"), None);
    }

    #[test]
    fn production_adapter_replays_inspection_admission_and_original_qualification() {
        use std::{cell::RefCell, collections::BTreeMap};
        let revision = "a".repeat(40);
        let path = ".github/workflows/ci.yaml";
        let workflow = "on: push\nconcurrency:\n  group: '${{ github.workflow_ref }}-${{ github.event_name }}-${{ github.head_ref || github.ref_name }}'\n  cancel-in-progress: true\njobs:\n  test:\n    runs-on: ubuntu-latest\n    steps:\n      - run: exit 0\n";
        let mut request: AdapterRequest = serde_json::from_value(json!({
            "schemaVersion":1,"operation":"inspect","coordinate":"forge.example/team/demo",
            "apiUrl":"https://forge.example/api","authority":"777","revision":null,"branch":null,
            "workflows":[],"requiredChecks":[]
        }))
        .unwrap();
        let mut responses = BTreeMap::from([
            (
                "repos/team/demo".into(),
                json!({"id":2,"full_name":"team/demo","archived":false,"disabled":false,"default_branch":"trunk","clone_url":"https://forge.example/team/demo.git"}),
            ),
            (
                "repos/team/demo/branches/trunk/protection".into(),
                json!({"required_status_checks":{"contexts":["test"],"checks":[{"context":"test","app_id":777}]}}),
            ),
            (
                "repos/team/demo/branches/trunk/protection/required_signatures".into(),
                json!({"enabled":false}),
            ),
            (
                "repos/team/demo/actions/workflows?per_page=100&page=1".into(),
                json!({"total_count":1,"workflows":[{"id":10,"path":path,"state":"active"}]}),
            ),
            (
                format!("repos/team/demo/contents/.github/workflows/ci.yaml?ref={revision}"),
                json!({"path":path,"type":"file","encoding":"base64","content":base64::engine::general_purpose::STANDARD.encode(workflow)}),
            ),
        ]);
        for (branch, run_id) in [("trunk", 42), ("maintenance/candidate", 43)] {
            let branch_key = encoded(branch);
            responses.insert(
                format!("repos/team/demo/branches/{branch_key}"),
                json!({"protected":branch == "trunk","commit":{"sha":revision}}),
            );
            responses.insert(
                format!("repos/team/demo/rules/branches/{branch_key}?per_page=100&page=1"),
                json!([]),
            );
            responses.insert(format!("repos/team/demo/actions/runs?head_sha={revision}&event=push&branch={branch_key}&per_page=100&page=1"), json!({"total_count":1,"workflow_runs":[{
                "id":run_id,"repository":{"id":2},"head_repository":{"id":2},"event":"push","head_sha":revision,
                "head_branch":branch,"path":path,"run_attempt":1,"check_suite_id":run_id+100,"status":"completed","conclusion":"success"
            }]}));
            responses.insert(format!("repos/team/demo/actions/runs/{run_id}/attempts/1/jobs?per_page=100&page=1"), json!({"total_count":1,"jobs":[{
                "id":run_id+200,"run_id":run_id,"run_attempt":1,"head_sha":revision,"name":"test","status":"completed","conclusion":"success",
                "steps":[{"status":"completed","conclusion":"success"}]
            }]}));
            responses.insert(
                format!("repos/team/demo/check-suites/{}", run_id + 100),
                json!({"id":run_id+100,"app":{"id":777},"head_sha":revision}),
            );
        }
        let responses = RefCell::new(responses);
        let calls = RefCell::new(Vec::new());
        let get = |path: &str| -> Result<Value> {
            calls.borrow_mut().push(path.to_owned());
            responses
                .borrow()
                .get(path)
                .cloned()
                .with_context(|| format!("unexpected replay endpoint {path}"))
        };
        let classic_calls = RefCell::new(Vec::new());
        let classic = |repository: &str, branch: &str, pull_request: bool| {
            assert_eq!(repository, "team/demo");
            classic_calls.borrow_mut().push(branch.to_owned());
            admit_classic_rules(branch, pull_request, |_| {
                Ok(json!({"data":{"repository":{"branchProtectionRules":{
                    "totalCount":0,"nodes":[],"pageInfo":{"hasNextPage":false,"endCursor":null}
                }}}}))
            })
        };
        let inspected = execute_with(&request, get, classic, refuse).unwrap();
        inspected.validate(&request).unwrap();
        assert_eq!(inspected.requirements.len(), 1);
        assert!(
            calls
                .borrow()
                .iter()
                .any(|path| path.ends_with("/protection/required_signatures"))
        );
        responses
            .borrow_mut()
            .get_mut("repos/team/demo/branches/trunk/protection/required_signatures")
            .unwrap()["enabled"] = json!(true);
        assert!(execute_with(&request, get, classic, refuse).is_err());
        responses
            .borrow_mut()
            .get_mut("repos/team/demo/branches/trunk/protection/required_signatures")
            .unwrap()["enabled"] = json!(false);
        request.operation = "admit".into();
        request.revision = Some(revision.clone());
        request.workflows = vec![path.into()];
        request.required_checks = inspected.requirements;
        request.plan = Some(crate::project::CiUpdatePlan::new(
            vec![crate::project::GeneratedFile {
                relative_path: path.into(),
                content: workflow.into(),
            }],
            vec![],
            vec![],
        ));
        for branch in ["maintenance/candidate", "trunk"] {
            request.branch = Some(branch.into());
            let admitted = execute_with(&request, get, classic, refuse).unwrap();
            admitted.validate(&request).unwrap();
            assert_eq!(
                admitted.checks[0].run,
                crate::review::canonical_digest(&request).unwrap()
            );
        }
        assert_eq!(
            &*classic_calls.borrow(),
            &["maintenance/candidate", "trunk"]
        );
        let inventory_key = "repos/team/demo/actions/workflows?per_page=100&page=1";
        responses.borrow_mut().get_mut(inventory_key).unwrap()["workflows"][0]["state"] =
            json!("disabled_manually");
        assert!(execute_with(&request, get, classic, refuse).is_err());
        responses.borrow_mut().get_mut(inventory_key).unwrap()["workflows"][0]["state"] =
            json!("active");
        request.operation = "qualify".into();
        request.plan = None;
        for (branch, run_id) in [("maintenance/candidate", 43), ("trunk", 42)] {
            request.branch = Some(branch.into());
            let qualified = execute_with(&request, get, classic, refuse).unwrap();
            qualified.validate(&request).unwrap();
            assert_eq!(qualified.status, "success");
            assert_eq!(qualified.checks[0].revision, revision);
            assert_eq!(qualified.checks[0].run, run_id.to_string());
            let key = format!(
                "repos/team/demo/actions/runs?head_sha={revision}&event=push&branch={}&per_page=100&page=1",
                encoded(branch)
            );
            responses.borrow_mut().get_mut(&key).unwrap()["workflow_runs"][0]["conclusion"] =
                json!("cancelled");
            assert!(execute_with(&request, get, classic, refuse).is_err());
            responses.borrow_mut().get_mut(&key).unwrap()["workflow_runs"][0]["conclusion"] =
                json!("success");
        }
        // The generator takes the same production path with an inferred workflow
        // and the current default branch bound into the original-run query.
        request.branch = None;
        request.workflows.clear();
        assert_eq!(
            execute_with(&request, get, classic, refuse).unwrap().status,
            "success"
        );
        responses.borrow_mut().remove(inventory_key);
        assert!(execute_with(&request, get, classic, refuse).is_err());
    }

    #[test]
    fn production_adapter_replays_pull_request_proposal_merge_and_close() {
        use std::cell::RefCell;
        let revision = "a".repeat(40);
        let list = "repos/team/demo/pulls?state=all&head=team%3Amaintenance%2Fcandidate&base=trunk&per_page=100&page=1";
        let open = json!({
            "number":7,"state":"open","merged_at":null,"merge_commit_sha":"f".repeat(40),"mergeable_state":"blocked",
            "head":{"ref":"maintenance/candidate","sha":revision,"repo":{"id":2}},"base":{"ref":"trunk","repo":{"id":2}}
        });
        let listed = RefCell::new(json!([]));
        let pull = RefCell::new(open.clone());
        let writes = RefCell::new(Vec::new());
        let source = "5".repeat(40);
        let target = RefCell::new(source.clone());
        let linear = RefCell::new(Some(true));
        let merge_method = RefCell::new("squash");
        let get = |path: &str| -> Result<Value> {
            Ok(match path {
                "repos/team/demo" => json!({
                    "id":2,"full_name":"team/demo","archived":false,"disabled":false,"default_branch":"trunk",
                    "clone_url":"https://forge.example/team/demo.git",
                    "allow_merge_commit":true,"allow_squash_merge":true,"allow_rebase_merge":true
                }),
                "repos/team/demo/pulls/7" => pull.borrow().clone(),
                "repos/team/demo/branches/trunk" => {
                    json!({"protected":true,"commit":{"sha":*target.borrow()}})
                }
                "repos/team/demo/branches/trunk/protection" => {
                    let enabled = (*linear.borrow()).context("protection needs admin access")?;
                    json!({"required_linear_history":{"enabled":enabled}})
                }
                _ if path == format!("repos/team/demo/commits/{revision}") => {
                    json!({"parents":[{"sha":source}]})
                }
                _ if path == list => listed.borrow().clone(),
                // Closing looks the branch up across targets.
                "repos/team/demo/pulls?state=all&head=team%3Amaintenance%2Fcandidate&per_page=100&page=1" => {
                    listed.borrow().clone()
                }
                _ => anyhow::bail!("unexpected replay endpoint {path}"),
            })
        };
        let send = |method: &str, path: &str, body: &Value| -> Result<Value> {
            writes.borrow_mut().push(format!("{method} {path}"));
            Ok(match (method, path) {
                ("POST", "repos/team/demo/pulls") => {
                    assert_eq!(
                        (&body["head"], &body["base"]),
                        (&json!("maintenance/candidate"), &json!("trunk"))
                    );
                    pull.borrow().clone()
                }
                ("PUT", "repos/team/demo/pulls/7/merge") => {
                    assert_eq!(
                        body,
                        &json!({"sha":revision,"merge_method":*merge_method.borrow()})
                    );
                    json!({"merged":true,"sha":"c".repeat(40)})
                }
                ("PATCH", "repos/team/demo/pulls/7") => {
                    assert_eq!(body, &json!({"state":"closed"}));
                    let mut closed = pull.borrow().clone();
                    closed["state"] = json!("closed");
                    closed
                }
                _ => anyhow::bail!("unexpected replay write {method} {path}"),
            })
        };
        let classic = |_: &str, _: &str, _: bool| -> Result<()> {
            anyhow::bail!("pull requests skip admission")
        };
        let mut request: AdapterRequest = serde_json::from_value(json!({
            "schemaVersion":2,"operation":"propose","coordinate":"forge.example/team/demo",
            "apiUrl":"https://forge.example/api","authority":"777","revision":revision,
            "branch":"maintenance/candidate","workflows":[],"requiredChecks":[],
            "landing":"pull-request","target":"trunk"
        }))
        .unwrap();
        let replay = |request: &AdapterRequest| {
            let response = execute_with(request, get, classic, send)?;
            Ok::<_, anyhow::Error>((response.status, response.change))
        };
        let (status, change) = replay(&request).unwrap();
        assert_eq!(
            (status.as_str(), change.unwrap().state.as_str()),
            ("success", "open")
        );
        assert_eq!(writes.take(), ["POST repos/team/demo/pulls"]);
        // Proposal is idempotent; an unmerged closed request is only history.
        let mut closed = open.clone();
        closed["number"] = json!(6);
        closed["state"] = json!("closed");
        *listed.borrow_mut() = json!([closed, open]);
        assert_eq!(replay(&request).unwrap().1.unwrap().id, "7");
        assert_eq!(writes.borrow().len(), 0);
        request.operation = "merge".into();
        request.change = Some("7".into());
        let (status, change) = replay(&request).unwrap();
        assert_eq!(
            (status.as_str(), change.unwrap().merge_commit),
            ("pending", None)
        );
        assert_eq!(writes.borrow().len(), 0);
        for (key, value) in [
            ("mergeable_state", json!("dirty")),
            (
                "head",
                json!({"ref":"maintenance/candidate","sha":"b".repeat(40),"repo":{"id":2}}),
            ),
            (
                "head",
                json!({"ref":"maintenance/candidate","sha":revision,"repo":{"id":3}}),
            ),
            ("base", json!({"ref":"main","repo":{"id":2}})),
        ] {
            let mut changed = open.clone();
            changed["mergeable_state"] = json!("clean");
            changed[key] = value;
            *pull.borrow_mut() = changed;
            assert!(replay(&request).is_err(), "{key}");
            assert_eq!(writes.borrow().len(), 0);
        }
        *pull.borrow_mut() = {
            let mut clean = open.clone();
            clean["mergeable_state"] = json!("clean");
            clean
        };
        // A target that moved past the candidate's source is never merged.
        *target.borrow_mut() = "6".repeat(40);
        assert_eq!(replay(&request).unwrap().0, "pending");
        assert_eq!(writes.borrow().len(), 0);
        *target.borrow_mut() = source.clone();
        // Linear history skips the allowed merge commit for squash.
        let (status, change) = replay(&request).unwrap();
        let change = change.unwrap();
        assert_eq!(
            (status.as_str(), change.state.as_str()),
            ("success", "merged")
        );
        assert_eq!(change.merge_commit, Some("c".repeat(40)));
        assert_eq!(writes.take(), ["PUT repos/team/demo/pulls/7/merge"]);
        *linear.borrow_mut() = Some(false);
        *merge_method.borrow_mut() = "merge";
        replay(&request).unwrap();
        assert_eq!(writes.take(), ["PUT repos/team/demo/pulls/7/merge"]);
        // Unreadable protection must not block a merge.
        *linear.borrow_mut() = None;
        replay(&request).unwrap();
        assert_eq!(writes.take(), ["PUT repos/team/demo/pulls/7/merge"]);
        request.operation = "close".into();
        assert_eq!(replay(&request).unwrap().1.unwrap().state, "closed");
        assert_eq!(writes.take(), ["PATCH repos/team/demo/pulls/7"]);
        // A request merged by a human is reported, never closed.
        pull.borrow_mut()["merged_at"] = json!("2026-10-26T00:00:00Z");
        let change = replay(&request).unwrap().1.unwrap();
        assert_eq!(
            (change.state.as_str(), change.merge_commit),
            ("merged", Some("f".repeat(40)))
        );
        assert_eq!(writes.borrow().len(), 0);
        request.change = None;
        pull.borrow_mut()["merged_at"] = Value::Null;
        let mut retargeted = open;
        retargeted["base"]["ref"] = json!("main");
        *listed.borrow_mut() = json!([closed, retargeted]);
        assert_eq!(replay(&request).unwrap().1.unwrap().state, "closed");
        assert_eq!(writes.take(), ["PATCH repos/team/demo/pulls/7"]);
        *listed.borrow_mut() = json!([closed]);
        let (status, change) = replay(&request).unwrap();
        assert_eq!(status, "success");
        assert!(change.is_none());
    }

    #[test]
    fn pull_request_inspection_relaxes_only_approving_review_protection() {
        let revision = "a".repeat(40);
        let protection = |reviews: Value| json!({"required_pull_request_reviews":reviews,"required_status_checks":null,"restrictions":null});
        let replay = |request: &AdapterRequest, protected: &Value| {
            execute_with(
                request,
                |path| {
                    Ok(match path {
                        "repos/team/demo" => {
                            json!({"id":2,"full_name":"team/demo","archived":false,"disabled":false,"default_branch":"trunk","clone_url":"https://forge.example/team/demo.git"})
                        }
                        "repos/team/demo/rules/branches/trunk?per_page=100&page=1" => json!([]),
                        "repos/team/demo/branches/trunk" => {
                            json!({"protected":true,"commit":{"sha":revision}})
                        }
                        "repos/team/demo/branches/trunk/protection" => protected.clone(),
                        "repos/team/demo/branches/trunk/protection/required_signatures" => {
                            json!({"enabled":false})
                        }
                        _ => anyhow::bail!("unexpected endpoint {path}"),
                    })
                },
                |_, _, _| Ok(()),
                refuse,
            )
        };
        let mut request: AdapterRequest = serde_json::from_value(json!({
            "schemaVersion":1,"operation":"inspect","coordinate":"forge.example/team/demo",
            "apiUrl":"https://forge.example/api","authority":"777","revision":null,"branch":null,
            "workflows":[],"requiredChecks":[]
        }))
        .unwrap();
        let reviewed = protection(json!({"required_approving_review_count":1}));
        assert!(
            replay(&request, &reviewed)
                .unwrap_err()
                .to_string()
                .contains("requires pull requests")
        );
        request.landing = Some("pull-request".into());
        request.schema_version = 2;
        let inspected = replay(&request, &reviewed).unwrap();
        assert_eq!(inspected.schema_version, 2);
        assert_ne!(
            inspected.policy_digest,
            replay(&request, &protection(Value::Null))
                .unwrap()
                .policy_digest
        );
        let mut restricted = reviewed;
        restricted["restrictions"] = json!({"users":[]});
        assert!(replay(&request, &restricted).is_err());
        let rule = |reviews: bool, pushes: bool| {
            json!({"data":{"repository":{"branchProtectionRules":{"totalCount":1,"nodes":[{
                "id":"rule","pattern":"trunk","restrictsPushes":pushes,"blocksCreations":false,
                "requiresCommitSignatures":false,"requiresApprovingReviews":reviews
            }],"pageInfo":{"hasNextPage":false,"endCursor":null}}}}})
        };
        admit_classic_rules("trunk", true, |_| Ok(rule(true, false))).unwrap();
        assert!(admit_classic_rules("trunk", false, |_| Ok(rule(true, false))).is_err());
        assert!(admit_classic_rules("trunk", true, |_| Ok(rule(true, true))).is_err());
    }

    #[test]
    fn new_workflow_admission_requires_actions_runners_secrets_and_variables() {
        use std::{cell::RefCell, collections::BTreeMap};
        let path = ".github/workflows/ci.yaml";
        let workflow = "on: push\njobs:\n  test:\n    runs-on: ubuntu-24.04\n    steps:\n      - run: echo ${{ secrets.ATTIC_TOKEN }} ${{ secrets.GITHUB_TOKEN }} ${{ vars.SIMIT_CI_ENGINE_REVISION }}\n  build:\n    strategy:\n      matrix:\n        include:\n          - runner: atlas-nix\n    runs-on: ${{ matrix.runner }}\n    steps:\n      - run: exit 0\n  combined:\n    runs-on: [self-hosted, atlas-nix]\n    steps:\n      - run: exit 0\n";
        let request: AdapterRequest = serde_json::from_value(json!({
            "schemaVersion":1,"operation":"admit","coordinate":"forge.example/team/demo",
            "apiUrl":"https://forge.example/api","authority":"777","revision":"a".repeat(40),
            "branch":"maintenance/candidate","workflows":[path],"requiredChecks":[],
            "plan":{"schema":"simit.ci-update-plan.v1","files":[{"relative_path":path,"content":workflow}],"obsolete":[]}
        }))
        .unwrap();
        let [permissions, runners, secrets, variables] = [
            "actions/permissions",
            "actions/runners?per_page=100&page=1",
            "actions/secrets?per_page=100&page=1",
            "actions/variables?per_page=100&page=1",
        ]
        .map(|key| format!("repos/team/demo/{key}"));
        let responses = RefCell::new(BTreeMap::from([
            (
                permissions.clone(),
                json!({"enabled":true,"allowed_actions":"all"}),
            ),
            (
                runners.clone(),
                json!({"total_count":1,"runners":[{"labels":[{"name":"self-hosted"},{"name":"Atlas-Nix"}]}]}),
            ),
            (
                secrets.clone(),
                json!({"total_count":1,"secrets":[{"name":"ATTIC_TOKEN"}]}),
            ),
            (
                variables.clone(),
                json!({"total_count":1,"variables":[{"name":"SIMIT_CI_ENGINE_REVISION"}]}),
            ),
        ]));
        let get = |key: &str| -> Result<Value> {
            responses
                .borrow()
                .get(key)
                .cloned()
                .with_context(|| format!("unexpected replay endpoint {key}"))
        };
        let introduced = BTreeSet::from([path.to_owned()]);
        admit_new_workflows(&request, &introduced, "repos/team/demo", &get).unwrap();
        // Registered paths never consult Actions policy.
        admit_new_workflows(&request, &BTreeSet::new(), "repos/team/demo", &|_| {
            anyhow::bail!("registered workflows need no policy request")
        })
        .unwrap();
        for (key, pointer, value, error) in [
            (
                &permissions,
                "/allowed_actions",
                json!("selected"),
                "all actions allowed",
            ),
            (
                &permissions,
                "/enabled",
                json!(false),
                "all actions allowed",
            ),
            (
                &runners,
                "/runners/0/labels/1/name",
                json!("other"),
                "atlas-nix",
            ),
            (
                &secrets,
                "/secrets/0/name",
                json!("OTHER"),
                "secrets.ATTIC_TOKEN",
            ),
            (
                &variables,
                "/variables/0/name",
                json!("OTHER"),
                "vars.SIMIT_CI_ENGINE_REVISION",
            ),
        ] {
            let original = responses.borrow()[key].clone();
            *responses
                .borrow_mut()
                .get_mut(key)
                .unwrap()
                .pointer_mut(pointer)
                .unwrap() = value;
            let message = admit_new_workflows(&request, &introduced, "repos/team/demo", &get)
                .unwrap_err()
                .to_string();
            assert!(message.contains(error), "{pointer}: {message}");
            responses.borrow_mut().insert(key.clone(), original);
        }
        assert_eq!(
            references(
                "${{ secrets.A }} inputs.secrets.B ${{secrets.C_1}} ${{ secrets['D-2'] }} ${{ vars['X'] }}",
                "secrets."
            )
            .unwrap(),
            BTreeSet::from(["A", "C_1", "D-2"])
        );
        assert!(references("${{ secrets[matrix.name] }}", "secrets.").is_err());
        assert!(references("${{ vars[format('{0}', 'X')] }}", "vars.").is_err());
        // One runner must carry every label a job requests.
        responses.borrow_mut().insert(
            runners,
            json!({"total_count":2,"runners":[{"labels":[{"name":"self-hosted"}]},{"labels":[{"name":"atlas-nix"}]}]}),
        );
        assert!(
            admit_new_workflows(&request, &introduced, "repos/team/demo", &get)
                .unwrap_err()
                .to_string()
                .contains("self-hosted")
        );
        for hosted in [
            "ubuntu-24.04",
            "ubuntu-latest",
            "ubuntu-24.04-arm",
            "macos-15",
            "windows-11-arm",
        ] {
            assert!(hosted_label(hosted), "{hosted}");
        }
        for other in [
            "ubuntu-not-a-real-runner",
            "ubuntu",
            "self-hosted",
            "windows-2022-gpu",
            "macos-",
        ] {
            assert!(!hosted_label(other), "{other}");
        }
    }

    #[test]
    fn signature_admission_requires_an_explicit_disabled_observation() {
        admit_signatures(&json!({"enabled":false})).unwrap();
        for invalid in [
            Value::Null,
            json!({}),
            json!({"enabled":true}),
            json!({"enabled":"false"}),
        ] {
            assert!(admit_signatures(&invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn workflow_state_admission_rejects_disabled_partial_and_duplicate_inventories() {
        let paths = BTreeSet::from([
            ".github/workflows/ci.yaml".into(),
            ".github/workflows/new.yaml".into(),
        ]);
        let active = json!({"id":1,"path":".github/workflows/ci.yaml","state":"active"});
        admit_workflow_states(&paths, &json!({"total_count":1,"workflows":[active]})).unwrap();
        // New paths are admitted only from a complete workflow registry.
        admit_workflow_states(&paths, &json!({"total_count":0,"workflows":[]})).unwrap();
        for state in [
            "disabled_manually",
            "disabled_inactivity",
            "deleted",
            "unknown",
        ] {
            let mut workflow = active.clone();
            workflow["state"] = json!(state);
            assert!(
                admit_workflow_states(&paths, &json!({"total_count":1,"workflows":[workflow]}))
                    .is_err()
            );
        }
        for invalid in [
            Value::Null,
            json!({"workflows":[active]}),
            json!({"total_count":2,"workflows":[active]}),
            json!({"total_count":2,"workflows":[active,active]}),
            json!({"total_count":1,"workflows":[{"id":1,"path":".github/workflows/ci.yaml"}]}),
        ] {
            assert!(admit_workflow_states(&paths, &invalid).is_err());
        }
    }

    fn generated_prebuild() -> crate::project::GeneratedFile {
        use crate::{
            config::{ArtifactsConfig, AtticConfig, PrebuildConfig},
            render::ci,
        };
        let attic: AtticConfig = serde_json::from_value(json!({
            "cache":"example", "url":"https://cache.example", "token_name":"example",
            "token_secret":"ATTIC_TOKEN"
        }))
        .unwrap();
        ci::github_prebuild_file(
            &BTreeMap::from([
                ("x86_64-linux".into(), "ubuntu-24.04".into()),
                ("aarch64-darwin".into(), "macos-15".into()),
            ]),
            &[".#default".into()],
            &PrebuildConfig {
                release_archives: true,
                publish_attic: true,
                attic_app: Some(".#push-cache".into()),
                ..Default::default()
            },
            &ArtifactsConfig {
                prebuild_binaries: true,
                ..Default::default()
            },
            Some(&attic),
        )
        .unwrap()
    }

    #[test]
    fn generated_prebuild_push_is_admitted_with_release_and_publication_conditions() {
        let file = generated_prebuild();
        let path = file.relative_path.to_str().unwrap();
        let source = json!({"path":path,"type":"file","encoding":"base64",
            "content":base64::engine::general_purpose::STANDARD.encode(&file.content)});
        for branch in ["maintenance/candidate", "trunk"] {
            let result = push_workflow(path, &source, Some(branch));
            assert!(result.is_ok(), "{branch}: {result:?}");
        }
        for (from, to) in [
            ("github.workflow_ref", "github.workflow"),
            ("-prebuild", ""),
            ("!inputs.release &&", "inputs.release &&"),
            ("if: ${{ inputs.release }}", "if: ${{ inputs.unproved }}"),
            ("if: ${{ inputs.release }}", "if: true"),
            ("name: Validate tag", "name: '${{ inputs.name }}'"),
            ("runner: macos-15", "runner: '${{ inputs.runner }}'"),
            // A job name must be proven from literal matrix values.
            (
                "runs-on: ${{ matrix.runner }}",
                "name: '${{ matrix.missing }}'\n    runs-on: ${{ matrix.runner }}",
            ),
            (
                "runs-on: ${{ matrix.runner }}",
                "name: '${{ inputs.name }}'\n    runs-on: ${{ matrix.runner }}",
            ),
            (
                "runs-on: ${{ matrix.runner }}",
                "name: build\n    runs-on: ${{ matrix.runner }}",
            ),
            ("include:", "other: [x86_64-linux]\n        include:"),
            (
                "  build:\n",
                "  extra:\n    steps:\n      - name: Extra\n        if: false\n        run: true\n  build:\n",
            ),
        ] {
            let changed = json!({"path":path,"type":"file","encoding":"base64",
                "content":base64::engine::general_purpose::STANDARD.encode(file.content.replace(from, to))});
            assert!(
                push_workflow(path, &changed, Some("maintenance/candidate")).is_err(),
                "{from} -> {to}"
            );
        }
    }

    #[test]
    fn installable_matrix_job_names_need_nonempty_literals() {
        for (value, admitted) in [
            ("nixpkgs#hello", true),
            ("", false),
            ("${{ inputs.target }}", false),
        ] {
            let yaml: serde_yaml::Value = serde_yaml::from_str(&format!(
                "strategy:\n  matrix:\n    installable: ['{value}']\n"
            ))
            .unwrap();
            let names = job_names(&serde_yaml::Value::String("build".into()), &yaml);
            if admitted {
                assert_eq!(names.unwrap(), BTreeSet::from([format!("build ({value})")]));
            } else {
                assert!(names.is_err(), "{value}");
            }
        }
    }

    #[test]
    fn templated_matrix_job_names_and_optional_steps_are_proven_from_source() {
        let save = crate::render::ci::step_conditions::cache_action("save");
        let workflow: serde_yaml::Value = serde_yaml::from_str(&format!(
            "jobs:\n  build:\n    name: build (${{{{ matrix.group }}}})\n    strategy:\n      matrix:\n        include:\n          - group: checks\n            installables: '[\".#a\"]'\n          - group: packages\n            installables: '[\".#b\"]'\n    steps:\n      - name: Build\n        run: build\n      - name: Diagnose\n        if: ${{{{ !cancelled() }}}}\n        run: diagnose\n      - name: Save\n        if: ${{{{ steps.export.outputs.save == 'true' }}}}\n        uses: {save}\n  changes:\n    name: Classify changed paths\n    steps:\n      - run: classify\n"
        ))
        .unwrap();
        let steps = push_steps(&workflow, false).unwrap();
        assert_eq!(
            steps.jobs.unwrap(),
            BTreeSet::from([
                "build (checks)".to_owned(),
                "build (packages)".to_owned(),
                "Classify changed paths".to_owned()
            ])
        );
        assert_eq!(steps.bound.len(), 2);
        assert_eq!(
            steps.bound["build (packages)"],
            BTreeMap::from([
                (2, ("Build".to_owned(), StepOutcome::Success)),
                (3, ("Diagnose".to_owned(), StepOutcome::Success)),
                (4, ("Save".to_owned(), StepOutcome::Either)),
            ])
        );
        assert!(StepOutcome::Either.admits(&json!("skipped")));
        assert!(StepOutcome::Either.admits(&json!("success")));
        assert!(!StepOutcome::Either.admits(&json!("failure")));
        assert!(!StepOutcome::Success.admits(&json!("skipped")));
        assert!(!StepOutcome::Skipped.admits(&json!("success")));
        // The same condition on a step that can do work is not optional.
        let masked: serde_yaml::Value = serde_yaml::from_str(
            "jobs:\n  build:\n    steps:\n      - name: Test\n        if: ${{ steps.export.outputs.save == 'true' }}\n        run: cargo test\n",
        )
        .unwrap();
        assert!(push_steps(&masked, false).is_err());
    }

    #[test]
    fn production_prebuild_qualification_binds_every_source_conditional_outcome() {
        let file = generated_prebuild();
        let path = file.relative_path.to_str().unwrap();
        let yaml: serde_yaml::Value = serde_yaml::from_str(&file.content).unwrap();
        let source_steps = yaml["jobs"]["build"]["steps"].as_sequence().unwrap();
        let revision = "a".repeat(40);
        for branch in ["maintenance/candidate", "trunk", "TRUNK"] {
            let mut request: AdapterRequest = serde_json::from_value(json!({
                "schemaVersion":2,"operation":"admit","coordinate":"forge.example/team/demo",
                "apiUrl":"https://forge.example/api","authority":"777","revision":revision,
                "branch":branch,"workflows":[path],"requiredChecks":[],"changedPaths":["flake.lock"],
                "plan":{"schema":"simit.ci-update-plan.v1","files":[{"relative_path":path,"content":file.content}],"obsolete":[]}
            })).unwrap();
            let mut steps = vec![
                json!({"number":1,"name":"Set up job","status":"completed","conclusion":"success"}),
            ];
            for (index, step) in source_steps.iter().enumerate() {
                let name = step["name"].as_str().unwrap();
                let runs = match name {
                    "Validate tag"
                    | "Build unsigned release archives"
                    | "Upload unsigned release archives" => false,
                    "Publish flake inputs to Attic" | "Upload flake input manifest" => {
                        branch != "maintenance/candidate"
                    }
                    _ => true,
                };
                steps.push(json!({"number":index+2,"name":name,"status":"completed","conclusion":if runs {"success"} else {"skipped"}}));
            }
            steps.push(json!({"number":100,"name":"Post Checkout","status":"completed","conclusion":"success"}));
            let jobs = json!({"total_count":3,"jobs":[
                {"id":8,"run_id":42,"run_attempt":1,"head_sha":revision,"name":"build (aarch64-darwin, macos-15)","status":"completed","conclusion":"success","steps":steps},
                {"id":9,"run_id":42,"run_attempt":1,"head_sha":revision,"name":"build (x86_64-linux, ubuntu-24.04)","status":"completed","conclusion":"success","steps":steps},
                // The docs gate itself always runs; only its gated jobs may skip.
                {"id":7,"run_id":42,"run_attempt":1,"head_sha":revision,"name":"Classify changed paths","status":"completed","conclusion":"success","steps":[{"number":1,"name":"Set up job","status":"completed","conclusion":"success"}]}
            ]});
            let replay = |request: &AdapterRequest, jobs: &Value| {
                execute_with(
                    request,
                    |endpoint| {
                        Ok(match endpoint {
                            "repos/team/demo" => {
                                json!({"id":2,"full_name":"team/demo","archived":false,"disabled":false,"default_branch":"trunk","clone_url":"https://forge.example/team/demo.git"})
                            }
                            "repos/team/demo/actions/workflows?per_page=100&page=1" => {
                                json!({"total_count":1,"workflows":[{"id":10,"path":path,"state":"active"}]})
                            }
                            "repos/team/demo/actions/runs/42/attempts/1/jobs?per_page=100&page=1" => {
                                jobs.clone()
                            }
                            "repos/team/demo/check-suites/5" => {
                                json!({"id":5,"app":{"id":777},"head_sha":revision})
                            }
                            _ if endpoint
                                == format!(
                                    "repos/team/demo/rules/branches/{}?per_page=100&page=1",
                                    encoded(branch)
                                ) =>
                            {
                                json!([])
                            }
                            _ if endpoint
                                == format!("repos/team/demo/branches/{}", encoded(branch)) =>
                            {
                                json!({"commit":{"sha":revision}})
                            }
                            _ if endpoint
                                == format!("repos/team/demo/contents/{path}?ref={revision}") =>
                            {
                                json!({"path":path,"type":"file","encoding":"base64","content":base64::engine::general_purpose::STANDARD.encode(&file.content)})
                            }
                            _ if endpoint
                                == format!(
                                    "repos/team/demo/actions/runs?head_sha={revision}&event=push&branch={}&per_page=100&page=1",
                                    encoded(branch)
                                ) =>
                            {
                                json!({"total_count":1,"workflow_runs":[{"id":42,"repository":{"id":2},"head_repository":{"id":2},"head_sha":revision,"path":path,"event":"push","run_attempt":1,"head_branch":branch,"check_suite_id":5,"status":"completed","conclusion":"success"}]})
                            }
                            _ => anyhow::bail!("unexpected endpoint {endpoint}"),
                        })
                    },
                    |_, _, _| Ok(()),
                    refuse,
                )
            };
            assert_eq!(replay(&request, &jobs).unwrap().status, "success");
            request.operation = "qualify".into();
            request.plan = None;
            request.changed_paths = None;
            request.schema_version = request.derived_version();
            assert_eq!(replay(&request, &jobs).unwrap().status, "success");
            let mut skipped = jobs.clone();
            skipped["jobs"][0]["conclusion"] = json!("skipped");
            skipped["jobs"][0]["steps"] = json!([]);
            assert!(replay(&request, &skipped).is_err());
            let release = steps
                .iter()
                .position(|step| step["name"] == "Validate tag")
                .unwrap();
            let publish = steps
                .iter()
                .position(|step| step["name"] == "Publish flake inputs to Attic")
                .unwrap();
            let build = steps
                .iter()
                .position(|step| step["name"] == "Build native Nix outputs")
                .unwrap();
            for (index, key, value) in [
                (release, "conclusion", json!("success")),
                (release, "name", json!("Unrelated skipped step")),
                (release, "number", json!(99)),
                (release, "status", json!("in_progress")),
                (build, "conclusion", json!("skipped")),
                (
                    publish,
                    "conclusion",
                    json!(if branch == "maintenance/candidate" {
                        "success"
                    } else {
                        "skipped"
                    }),
                ),
                (publish, "conclusion", json!("failure")),
            ] {
                let mut changed = jobs.clone();
                changed["jobs"][0]["steps"][index][key] = value;
                assert!(
                    replay(&request, &changed).is_err(),
                    "{branch}: {index}/{key}"
                );
            }
            let mut missing = jobs.clone();
            missing["jobs"][0]["steps"]
                .as_array_mut()
                .unwrap()
                .remove(release);
            assert!(replay(&request, &missing).is_err());
            let mut missing = jobs.clone();
            missing["jobs"][0]["steps"]
                .as_array_mut()
                .unwrap()
                .remove(build);
            assert!(replay(&request, &missing).is_err());
            let mut missing = jobs.clone();
            missing["total_count"] = json!(1);
            missing["jobs"].as_array_mut().unwrap().pop();
            assert!(replay(&request, &missing).is_err());
            let mut duplicate = jobs.clone();
            duplicate["jobs"][0]["steps"]
                .as_array_mut()
                .unwrap()
                .push(steps[release].clone());
            assert!(replay(&request, &duplicate).is_err());
            let mut duplicate = jobs;
            duplicate["jobs"][1]["name"] = duplicate["jobs"][0]["name"].clone();
            assert!(replay(&request, &duplicate).is_err());
        }
    }

    #[test]
    fn generated_rust_primary_concurrency_is_admitted_without_accepting_nearby_unsafe_groups() {
        use crate::{
            cli::{CiProvider, Platform, Runtime, WorkspaceStrategy},
            render::ci::{self, CiOptions, FilesRequest, SelfCheckOptions},
            user_config::{ResolvedCiRunners, ResolvedRunner},
        };
        let package = serde_json::from_value(json!({
            "id":"demo", "name":"demo", "version":"0.1.0", "manifest_path":"/demo/Cargo.toml"
        }))
        .unwrap();
        let runner = ResolvedRunner {
            name: None,
            labels: vec!["ubuntu-24.04".into()],
        };
        let runners = ResolvedCiRunners {
            ci: runner.clone(),
            release: runner,
            windows: None,
        };
        for runtime in [Runtime::Cargo, Runtime::Nix] {
            for (workspace_strategy, separate_events) in [
                (WorkspaceStrategy::Members, false),
                (WorkspaceStrategy::Aggregate, false),
                (WorkspaceStrategy::Aggregate, true),
            ] {
                let files = ci::primary_files(FilesRequest {
                    provider: CiProvider::Actions,
                    platform: Platform::Github,
                    crow: &CrowCiConfig::default(),
                    runtime,
                    package: &package,
                    file_suffix: None,
                    self_check: SelfCheckOptions {
                        enabled: false,
                        release: false,
                        runner_override: None,
                        windows_runner_override: None,
                        packages: &[],
                        workspace: true,
                    },
                    runners: &runners,
                    step_runners: &BTreeMap::default(),
                    options: CiOptions {
                        separate_events,
                        workspace_strategy,
                        ..Default::default()
                    },
                })
                .unwrap();
                let generated = &files[0];
                let path = generated.relative_path.to_str().unwrap();
                let source = |content: &str| {
                    json!({"path":path,"type":"file","encoding":"base64",
                    "content":base64::engine::general_purpose::STANDARD.encode(content)})
                };
                for branch in ["simit/update/0123456789abcdef", "trunk"] {
                    assert!(
                        push_workflow(path, &source(&generated.content), Some(branch)).unwrap(),
                        "{runtime:?} {workspace_strategy:?} separate_events={separate_events}"
                    );
                }
                if workspace_strategy == WorkspaceStrategy::Aggregate && !separate_events {
                    for (from, to) in [
                        (
                            "group: ${{ github.workflow_ref }}-",
                            "group: ${{ github.workflow }}-",
                        ),
                        (
                            "github.event.pull_request.head.repo.full_name || github.repository",
                            "github.repository",
                        ),
                        (
                            "cancel-in-progress: true",
                            "cancel-in-progress: '${{ inputs.cancel }}'",
                        ),
                    ] {
                        let changed = generated.content.replace(from, to);
                        assert_ne!(changed, generated.content, "missing mutation {from}");
                        assert!(
                            push_workflow(path, &source(&changed), Some("trunk")).is_err(),
                            "{from}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn generated_k8s_profile_concurrency_and_catalog_runs_on_are_admitted_fail_closed() {
        use crate::{
            cli::{CiProvider, Platform, Runtime},
            config::RunnerProfile,
            render::ci::{self, CiOptions, FilesRequest, SelfCheckOptions},
            user_config::{ResolvedCiRunners, ResolvedRunner},
        };
        let package = serde_json::from_value(json!({
            "id":"demo", "name":"demo", "version":"0.1.0", "manifest_path":"/demo/Cargo.toml"
        }))
        .unwrap();
        let runner = ResolvedRunner {
            name: None,
            labels: vec!["ubuntu-24.04".into()],
        };
        let runners = ResolvedCiRunners {
            ci: runner.clone(),
            release: runner,
            windows: None,
        };
        let files = ci::primary_files(FilesRequest {
            provider: CiProvider::Actions,
            platform: Platform::Github,
            crow: &CrowCiConfig::default(),
            runtime: Runtime::Nix,
            package: &package,
            file_suffix: None,
            self_check: SelfCheckOptions {
                enabled: false,
                release: false,
                runner_override: None,
                windows_runner_override: None,
                packages: &[],
                workspace: false,
            },
            runners: &runners,
            step_runners: &BTreeMap::default(),
            options: CiOptions {
                runner_profile: Some(RunnerProfile::CanixK8sV1),
                ..Default::default()
            },
        })
        .unwrap();
        let generated = &files[0];
        let path = generated.relative_path.to_str().unwrap();
        let source = |content: &str| {
            json!({"path":path,"type":"file","encoding":"base64",
            "content":base64::engine::general_purpose::STANDARD.encode(content)})
        };
        // Generated k8s profile workflow passes push_workflow admission (concurrency + step outcomes).
        assert!(push_workflow(path, &source(&generated.content), Some("trunk")).unwrap());
        let options = CiOptions {
            runner_profile: Some(RunnerProfile::CanixK8sV1),
            k8s_consolidation: crate::config::K8sConsolidation::Consolidated,
            with_nix_cargo_cache: true,
            required_gates: ["one", "two"]
                .into_iter()
                .map(|id| {
                    serde_json::from_value(json!({"id": id, "run": "nix build .#test"})).unwrap()
                })
                .collect(),
            ..Default::default()
        };
        let (serial, _) = ci::consolidation::render_consolidated_rust_workflow(
            &[package],
            SelfCheckOptions {
                enabled: false,
                release: false,
                runner_override: None,
                windows_runner_override: None,
                packages: &[],
                workspace: false,
            },
            &runners,
            &options,
            options.k8s_profile_context().unwrap(),
        )
        .unwrap();
        assert!(push_workflow(path, &source(&serial.content), Some("trunk")).unwrap());
        // Static catalog runs-on expression resolves to hosted fallback when toggle is unset,
        // and ALSO requires the ARC scale-set label when its enable variable is `"true"`.
        let parsed: serde_yaml::Value = serde_yaml::from_str(&generated.content).unwrap();
        let empty_vars = BTreeMap::new();
        let labels = runner_labels(&parsed["jobs"]["test"], &empty_vars).unwrap();
        assert_eq!(labels, vec![vec!["ubuntu-24.04".to_owned()]]);
        let enabled_vars =
            BTreeMap::from([("CANIX_K8S_CPU_V1_ENABLED".to_owned(), "true".to_owned())]);
        let enabled_labels = runner_labels(&parsed["jobs"]["test"], &enabled_vars).unwrap();
        assert_eq!(
            enabled_labels,
            vec![
                vec!["ubuntu-24.04".to_owned()],
                vec!["canix-k8s-cpu-v1".to_owned()],
            ]
        );
        // Arbitrary non-catalog expression still fails closed!
        let mut arbitrary_job = parsed["jobs"]["test"].clone();
        arbitrary_job["runs-on"] =
            serde_yaml::Value::String("${{ github.event.pull_request.title }}".into());
        assert!(runner_labels(&arbitrary_job, &empty_vars).is_err());
        // Arbitrary qualification step guarded by runner.environment == 'self-hosted' is REJECTED!
        let arbitrary_step: serde_yaml::Value = serde_yaml::from_str(
            "name: Run tests\nif: ${{ runner.environment == 'self-hosted' }}\nrun: cargo test\n",
        )
        .unwrap();
        assert!(step_outcome(&arbitrary_step, true).is_err());
        // Mutating cancel-in-progress to cancel protected pushes fails concurrency admission!
        let unsafe_cancel = generated.content.replace(
            "cancel-in-progress: ${{ github.event_name == 'pull_request' }}",
            "cancel-in-progress: ${{ github.event_name == 'push' }}",
        );
        assert_ne!(unsafe_cancel, generated.content);
        assert!(push_workflow(path, &source(&unsafe_cancel), Some("trunk")).is_err());
    }

    #[test]
    fn workflow_concurrency_admission_requires_path_and_ref_isolation() {
        let path = ".github/workflows/ci.yaml";
        for (concurrency, accepted) in [
            ("", true),
            ("concurrency: shared\n", false),
            (
                "concurrency:\n  group: shared\n  cancel-in-progress: true\n",
                false,
            ),
            (
                "concurrency:\n  group: shared\n  cancel-in-progress: false\n",
                false,
            ),
            (
                "concurrency:\n  group: '${{ github.workflow }}-${{ github.ref }}'\n  cancel-in-progress: true\n",
                false,
            ),
            (
                "concurrency:\n  group: '${{ github.workflow_ref }}'\n  cancel-in-progress: true\n",
                true,
            ),
            (
                "concurrency:\n  group: '${{ github.workflow_ref }}-${{ github.ref }}'\n  cancel-in-progress: false\n",
                true,
            ),
            (
                "concurrency:\n  group: '${{ github.workflow_ref }}-${{ github.event_name }}-${{ github.head_ref || github.ref_name }}'\n  cancel-in-progress: true\n",
                true,
            ),
            (
                "concurrency:\n  group: '${{ github.workflow_ref }}'\n  cancel-in-progress: '${{ inputs.cancel }}'\n",
                false,
            ),
        ] {
            let file = json!({"path":path,"type":"file","encoding":"base64","content":base64::engine::general_purpose::STANDARD.encode(format!("name: CI\non: push\n{concurrency}jobs:\n  test:\n    runs-on: ubuntu-latest\n    steps:\n      - run: exit 0\n"))});
            assert_eq!(
                push_workflow(path, &file, Some("maintenance/candidate")).is_ok(),
                accepted,
                "{concurrency}"
            );
        }
        for cancel in ["true", "false"] {
            let file = json!({"path":path,"type":"file","encoding":"base64","content":base64::engine::general_purpose::STANDARD.encode(format!("on: push\njobs:\n  test:\n    concurrency:\n      group: shared\n      cancel-in-progress: {cancel}\n    runs-on: ubuntu-latest\n    steps:\n      - run: exit 0\n"))});
            assert!(push_workflow(path, &file, Some("trunk")).is_err());
        }
        let paths = [".github/workflows/CI.yaml".into(), path.into()];
        assert!(requested_workflows(&paths, Some("trunk"), |path| Ok(json!({"path":path,"type":"file","encoding":"base64","content":base64::engine::general_purpose::STANDARD.encode("on: push\njobs:\n  test:\n    runs-on: ubuntu-latest\n    steps:\n      - run: exit 0\n")}))).is_err());
    }

    #[test]
    fn inspection_rejects_external_unbound_and_incomplete_required_checks() {
        for app in [json!(42), json!(-1), Value::Null] {
            let policy = json!({"required_status_checks":{"contexts":["test"],"checks":[{"context":"test","app_id":app}]}});
            assert!(protection_requirements(&policy, 777).is_err());
        }
        let mut policy = json!({"required_status_checks":{"contexts":["test"],"checks":[{"context":"test","app_id":777}]}});
        let admitted = protection_requirements(&policy, 777).unwrap();
        assert_eq!(admitted.len(), 1);
        assert_eq!(admitted[0].name, "test");
        assert_eq!(admitted[0].authority, "777");
        policy["required_status_checks"]["contexts"] = json!(["missing"]);
        assert!(protection_requirements(&policy, 777).is_err());
        assert_eq!(protection_requirements(&Value::Null, 777).unwrap().len(), 0);
    }

    #[test]
    fn inspection_rejects_push_restrictions_before_status_check_admission() {
        for status in [
            Value::Null,
            json!({"contexts":["test"],"checks":[{"context":"test","app_id":777}]}),
        ] {
            for restrictions in [
                json!({"users":[],"teams":[],"apps":[]}),
                json!({"users":[{"login":"operator"}]}),
                json!({"teams":[{"slug":"maintainers"}]}),
                json!({"apps":[{"id":777}]}),
            ] {
                let mut protection =
                    json!({"restrictions":restrictions,"required_status_checks":status});
                assert!(
                    protection_requirements(&protection, 777)
                        .unwrap_err()
                        .to_string()
                        .contains("push-restricted target")
                );
                protection["restrictions"] = Value::Null;
                protection_requirements(&protection, 777).unwrap();
            }
        }
    }

    #[test]
    fn inspection_rejects_locked_targets_with_or_without_required_checks() {
        for status in [
            Value::Null,
            json!({"contexts":["test"],"checks":[{"context":"test","app_id":777}]}),
        ] {
            let mut protection =
                json!({"lock_branch":{"enabled":true},"required_status_checks":status});
            assert!(
                protection_requirements(&protection, 777)
                    .unwrap_err()
                    .to_string()
                    .contains("target branch is locked")
            );
            protection["lock_branch"]["enabled"] = json!(false);
            protection_requirements(&protection, 777).unwrap();
            protection["lock_branch"]["enabled"] = json!("false");
            assert!(protection_requirements(&protection, 777).is_err());
        }
    }

    #[test]
    fn classic_protection_admission_covers_uncreated_refs_and_all_pages() {
        let page = |nodes: Value, more: bool, cursor: Value, total: u64| {
            json!({
                "data":{"repository":{"branchProtectionRules":{
                    "totalCount":total,"nodes":nodes,
                    "pageInfo":{"hasNextPage":more,"endCursor":cursor}
                }}}
            })
        };
        let rule = |pattern: &str, pushes: bool, creations: bool| {
            json!({
                "id":"rule-1", "pattern":pattern, "restrictsPushes":pushes, "blocksCreations":creations,
                "requiresCommitSignatures":false, "requiresApprovingReviews":false
            })
        };
        for field in ["requiresCommitSignatures", "requiresApprovingReviews"] {
            let mut protected = rule("maintenance/*", false, false);
            protected[field] = json!(true);
            assert!(
                admit_classic_rules("maintenance/uncreated", false, |_| Ok(page(
                    json!([protected]),
                    false,
                    Value::Null,
                    1
                )))
                .is_err()
            );
            let mut missing = rule("maintenance/*", false, false);
            missing.as_object_mut().unwrap().remove(field);
            assert!(
                admit_classic_rules("maintenance/uncreated", false, |_| Ok(page(
                    json!([missing]),
                    false,
                    Value::Null,
                    1
                )))
                .is_err()
            );
        }
        for (pushes, creations) in [(true, true), (true, false), (false, true)] {
            for pattern in [
                "maintenance/*",
                "maintenance/**",
                "maintenance/0123456789abcdef",
            ] {
                assert!(
                    admit_classic_rules("maintenance/0123456789abcdef", false, |_| Ok(page(
                        json!([rule(pattern, pushes, creations)]),
                        false,
                        Value::Null,
                        1
                    )))
                    .unwrap_err()
                    .to_string()
                    .contains("restricted classic protection")
                );
            }
        }
        admit_classic_rules("maintenance/uncreated", false, |_| {
            Ok(page(
                json!([rule("trunk", true, true)]),
                false,
                Value::Null,
                1,
            ))
        })
        .unwrap();
        admit_classic_rules("maintenance/uncreated", false, |_| {
            Ok(page(
                json!([rule("maintenance/*", false, false)]),
                false,
                Value::Null,
                1,
            ))
        })
        .unwrap();
        admit_classic_rules("maintenance/uncreated", false, |_| {
            Ok(page(json!([]), false, Value::Null, 0))
        })
        .unwrap();
        let first = (0..100)
            .map(|id| {
                let mut entry = rule(&format!("other-{id}"), true, true);
                entry["id"] = json!(format!("rule-{id}"));
                entry
            })
            .collect::<Vec<_>>();
        assert!(
            admit_classic_rules("maintenance/uncreated", false, |cursor| Ok(
                if cursor.is_none() {
                    page(json!(first), true, json!("next"), 101)
                } else {
                    assert_eq!(cursor, Some("next"));
                    let mut last = rule("maintenance/*", true, true);
                    last["id"] = json!("last");
                    page(json!([last]), false, Value::Null, 101)
                }
            ))
            .is_err()
        );
        admit_classic_rules("maintenance/uncreated", false, |cursor| {
            Ok(if cursor.is_none() {
                page(json!(first), true, json!("next"), 101)
            } else {
                let mut last = rule("other/*", true, true);
                last["id"] = json!("last");
                page(json!([last]), false, Value::Null, 101)
            })
        })
        .unwrap();
        for invalid in [
            Value::Null,
            json!({"data":{"repository":null}}),
            json!({"errors":[{"message":"unavailable"}]}),
            page(json!([]), false, Value::Null, 1),
            page(json!([rule("other", true, true)]), true, Value::Null, 2),
            page(
                json!([rule("other", true, true), rule("other", true, true)]),
                false,
                Value::Null,
                2,
            ),
            page(
                json!([{"id":"bad","pattern":"maintenance/*","restrictsPushes":null,"blocksCreations":false}]),
                false,
                Value::Null,
                1,
            ),
            page(
                json!([rule("maintenance/[ab]", true, true)]),
                false,
                Value::Null,
                1,
            ),
        ] {
            assert!(
                admit_classic_rules("maintenance/uncreated", false, |_| Ok(invalid.clone()))
                    .is_err()
            );
        }
        assert!(
            admit_classic_rules("maintenance/uncreated", false, |_| anyhow::bail!(
                "classic inventory unavailable"
            ))
            .is_err()
        );
    }

    #[test]
    fn ruleset_admission_checks_the_exact_uncreated_maintenance_branch() {
        let endpoint = "repos/team/demo";
        let rules = |path: &str| -> Result<Value> {
            Ok(match path {
                "repos/team/demo/rules/branches/custom-default" => json!([]),
                "repos/team/demo/rules/branches/maintenance%2F0123456789abcdef" => {
                    json!([{"type":"creation"}])
                }
                _ => panic!("unexpected branch rules request: {path}"),
            })
        };
        admit_rules(endpoint, "custom-default", rules).unwrap();
        assert!(
            admit_rules(endpoint, "maintenance/0123456789abcdef", rules)
                .unwrap_err()
                .to_string()
                .contains("active rulesets")
        );
        admit_rules(endpoint, "maintenance/uncreated", |path| {
            assert_eq!(
                path,
                "repos/team/demo/rules/branches/maintenance%2Funcreated"
            );
            Ok(json!([]))
        })
        .unwrap();
        for invalid in [Value::Null, json!({}), json!({"rules":[]})] {
            assert!(
                admit_rules(endpoint, "maintenance/uncreated", |_| Ok(invalid.clone())).is_err()
            );
        }
        assert!(
            admit_rules(endpoint, "maintenance/uncreated", |_| anyhow::bail!(
                "rules inventory unavailable"
            ))
            .is_err()
        );
    }

    #[test]
    fn paginated_job_inventory_preserves_and_enforces_the_reported_total() {
        assert!(collection("jobs", |_| Ok(json!({"total_count":2,"jobs":[{"id":1}]}))).is_err());
        assert!(collection("jobs", |_| Ok(json!({"jobs":[{"id":1}]}))).is_err());
        let first = (0..100).map(|id| json!({"id":id})).collect::<Vec<_>>();
        let complete = collection("jobs", |page| {
            Ok(if page == 1 {
                json!({"total_count":101,"jobs":first})
            } else {
                json!({"total_count":101,"jobs":[{"id":100}]})
            })
        })
        .unwrap();
        assert_eq!(complete["total_count"], 101);
        assert_eq!(complete["jobs"].as_array().unwrap().len(), 101);
        assert!(
            collection("jobs", |page| Ok(if page == 1 {
                json!({"total_count":101,"jobs":first})
            } else {
                json!({"total_count":100,"jobs":[]})
            }))
            .is_err()
        );
    }

    #[test]
    fn unrelated_failed_or_ambiguous_workflows_do_not_gate_generator_checks() {
        let runs = [
            json!({"id":1,"head_branch":"custom-default","path":".github/workflows/ci.yaml"}),
            json!({"id":2,"head_branch":"maintenance/candidate","path":".github/workflows/ci.yaml","conclusion":"failure"}),
            json!({"id":3,"head_branch":"custom-default","path":".github/workflows/docs.yaml","conclusion":"failure"}),
            json!({"id":4,"head_branch":"custom-default","path":".github/workflows/docs.yaml","conclusion":"failure"}),
        ];
        let paths = generator_workflow_paths(&runs, "custom-default", |run| {
            assert_ne!(run["id"], 2, "unrelated branch entered qualification");
            Ok(run["id"] == 1)
        })
        .unwrap();
        assert_eq!(paths, BTreeSet::from([".github/workflows/ci.yaml".into()]));
        assert_eq!(
            generator_workflow_paths(&runs, "custom-default", |_| Ok(false))
                .unwrap()
                .len(),
            0
        );
    }

    #[test]
    fn shared_job_names_qualify_only_after_each_workflow_succeeds() {
        let revision = "a".repeat(40);
        let request: AdapterRequest = serde_json::from_value(json!({
            "schemaVersion":1,"operation":"qualify","coordinate":"forge.example/team/demo",
            "apiUrl":"https://forge.example/api","credentialFile":null,"authority":"777",
            "revision":revision,"branch":"maintenance/test","workflows":[],
            "requiredChecks":[{"name":"test","authority":"777"}]
        }))
        .unwrap();
        let mut response: AdapterResponse = serde_json::from_value(json!({
            "schemaVersion":1,"coordinate":request.coordinate,"repositoryId":"2",
            "defaultBranch":"trunk","revision":revision,"remote":"https://forge.example/team/demo.git",
            "policyDigest":"b".repeat(64),"requirements":[],"status":"success","checks":[]
        })).unwrap();
        for (id, path) in [
            (42, ".github/workflows/first.yaml"),
            (43, ".github/workflows/second.yaml"),
        ] {
            let run = json!({"id":id,"repository":{"id":2},"head_repository":{"id":2},"event":"push","head_sha":revision,"head_branch":"maintenance/test","path":path,"run_attempt":1,"check_suite_id":5,"status":"completed","conclusion":"success"});
            let suite = json!({"id":5,"app":{"id":777},"head_sha":revision});
            let jobs = json!({"total_count":1,"jobs":[{"id":8,"run_id":id,"run_attempt":1,"head_sha":revision,"name":"test","status":"completed","conclusion":"success","steps":[{"number":1,"status":"completed","conclusion":"success"}]}]});
            assert!(
                admit_run(
                    (2, 777),
                    (&revision, Some("maintenance/test"), path),
                    &run,
                    &jobs,
                    &suite,
                    &PushSteps::default(),
                )
                .unwrap()
            );
            record_checks(&mut response, jobs["jobs"].as_array().unwrap(), 777, id).unwrap();
            let mut failed_jobs = jobs.clone();
            failed_jobs["jobs"][0]["steps"][0]["conclusion"] = json!("failure");
            assert!(
                admit_run(
                    (2, 777),
                    (&revision, Some("maintenance/test"), path),
                    &run,
                    &failed_jobs,
                    &suite,
                    &PushSteps::default(),
                )
                .is_err()
            );
        }
        response.validate(&request).unwrap();
        assert_eq!(response.checks.len(), 1);
    }

    #[test]
    fn actions_adapter_selects_push_triggers_from_owned_source_inventory() {
        let paths = [
            "deny.toml",
            ".crow/build.yaml",
            ".github/workflows/ci.yaml",
            ".github/workflows/manual.yml",
        ]
        .map(str::to_owned);
        let selected = requested_workflows(&paths, None, |path| Ok(json!({"path":path,"type":"file","encoding":"base64","content":base64::engine::general_purpose::STANDARD.encode(if path.ends_with("manual.yml") {"on: workflow_dispatch\n"} else {"on: [push, pull_request]\njobs:\n  test:\n    runs-on: ubuntu-latest\n    steps:\n      - run: exit 0\n"})}))).unwrap();
        assert_eq!(
            selected,
            BTreeSet::from([".github/workflows/ci.yaml".into()])
        );
        for trigger in [
            "push",
            "[push, pull_request]",
            "\n  push:\n    branches: [trunk]",
        ] {
            let file = json!({"path":paths[2],"type":"file","encoding":"base64","content":base64::engine::general_purpose::STANDARD.encode(format!("on: {trigger}\njobs:\n  test:\n    runs-on: ubuntu-latest\n    steps:\n      - run: exit 0\n"))});
            assert!(push_workflow(&paths[2], &file, Some("trunk")).unwrap());
        }
        assert!(requested_workflows(&paths, None, |_| Ok(Value::Null)).is_err());
    }

    #[test]
    fn generated_path_gate_proves_required_installable_jobs_only_for_code() {
        let installable = ".#checks.x86_64-linux.build-train-module";
        let file = crate::render::ci::nix_build_matrix_file(
            crate::cli::Platform::Github,
            &crate::user_config::ResolvedRunner {
                name: None,
                labels: vec!["ubuntu-latest".into()],
            },
            &[installable.into(), ".#checks.x86_64-linux.other".into()],
            &[],
            &[],
            &[],
        )
        .unwrap();
        let path = file.relative_path.to_str().unwrap();
        let context = format!("build ({installable})");
        let mut request: AdapterRequest = serde_json::from_value(json!({
            "schemaVersion":2,"operation":"admit","coordinate":"forge.example/team/demo",
            "apiUrl":"https://forge.example/api","credentialFile":null,"authority":"777",
            "revision":"a".repeat(40),"branch":"simit/update/candidate","workflows":[path],
            "requiredChecks":[{"name":context,"authority":"777"}],
            "changedPaths":["flake.lock"]
        }))
        .unwrap();
        request.plan = Some(crate::project::CiUpdatePlan::new(
            vec![file.clone()],
            vec![],
            vec![],
        ));
        request.validate().unwrap();
        admit_workflows(&request).unwrap();
        request.changed_paths = Some(vec!["CHANGELOG.md".into()]);
        assert!(
            admit_workflows(&request)
                .unwrap_err()
                .to_string()
                .contains("does not prove")
        );
        request.changed_paths = Some(vec!["flake.lock".into()]);
        request.plan.as_mut().unwrap().files[0].content =
            file.content.replace("fetch-depth: 0", "fetch-depth: 1");
        assert!(
            admit_workflows(&request)
                .unwrap_err()
                .to_string()
                .contains("not the generated classification job")
        );
    }

    #[test]
    fn admission_rejects_required_contexts_outside_owned_literal_jobs() {
        let path = ".github/workflows/ci.yaml";
        let mut request: AdapterRequest = serde_json::from_value(json!({
            "schemaVersion":1,"operation":"admit","coordinate":"forge.example/team/demo",
            "apiUrl":"https://forge.example/api","credentialFile":null,"authority":"777",
            "revision":"a".repeat(40),"branch":"maintenance/candidate","workflows":[path],
            "requiredChecks":[{"name":"test","authority":"777"}],
            "plan":{"schema":"simit.ci-update-plan.v1","files":[],"obsolete":[]}
        }))
        .unwrap();
        for (event, job, accepted) in [
            ("push", "runs-on: ubuntu-latest", true),
            ("push", "name: test\n    runs-on: ubuntu-latest", true),
            (
                "push",
                "name: hand-maintained-check\n    runs-on: ubuntu-latest",
                false,
            ),
            (
                "push",
                "name: '${{ github.job }}'\n    runs-on: ubuntu-latest",
                false,
            ),
            (
                "push",
                "strategy:\n      matrix:\n        os: [ubuntu-latest]\n    runs-on: '${{ matrix.os }}'",
                false,
            ),
            ("workflow_dispatch", "runs-on: ubuntu-latest", false),
        ] {
            request.plan.as_mut().unwrap().files = vec![crate::project::GeneratedFile {
                relative_path: path.into(),
                content: format!(
                    "on: {event}\njobs:\n  test:\n    {job}\n    steps:\n      - run: exit 0\n"
                ),
            }];
            request.validate().unwrap();
            let result = admit_workflows(&request);
            assert_eq!(result.is_ok(), accepted, "{event}: {job}: {result:?}");
        }
        let plan = request.plan.as_mut().unwrap();
        plan.files[0].content = "on: push\njobs:\n  owned:\n    runs-on: ubuntu-latest\n    steps:\n      - run: exit 0\n".into();
        plan.files.push(crate::project::GeneratedFile {
            relative_path: ".github/workflows/unrequested.yaml".into(),
            content: "on: push\njobs:\n  test:\n    runs-on: ubuntu-latest\n    steps:\n      - run: exit 0\n".into(),
        });
        assert!(
            admit_workflows(&request)
                .unwrap_err()
                .to_string()
                .contains("required check test is not provably produced")
        );
        request.required_checks[0].name = "owned".into();
        admit_workflows(&request).unwrap();
    }

    #[test]
    fn workflow_admission_rejects_excluded_maintenance_refs_before_push() {
        let path = ".github/workflows/ci.yaml";
        let branch = "maintenance/0123456789abcdef";
        for (filters, admitted) in [
            ("branches: [trunk]", false),
            ("branches: ['**']", true),
            ("branches: ['*']", false),
            ("branches: ['maintenance/**']", true),
            ("branches: ['**', '!maintenance/**']", false),
            ("branches: ['**', '!maintenance/**', 'maintenance/*']", true),
            ("branches-ignore: ['maintenance/**']", false),
            ("branches-ignore: [docs]", true),
            ("tags: ['v*']", false),
            ("paths: ['src/**']", false),
            ("paths-ignore: ['.github/**']", false),
            ("branches: ['maintenance/?*']", false),
        ] {
            let file = json!({"path":path,"type":"file","encoding":"base64","content":base64::engine::general_purpose::STANDARD.encode(format!("on:\n  push:\n    {filters}\njobs:\n  test:\n    runs-on: ubuntu-latest\n    steps:\n      - run: exit 0\n"))});
            assert_eq!(
                push_workflow(path, &file, Some(branch)).is_ok(),
                admitted,
                "{filters}"
            );
        }
    }
    #[test]
    fn workflow_admission_rejects_masked_and_opaque_step_outcomes() {
        let path = ".github/workflows/ci.yaml";
        for (job, admitted) in [
            (
                "runs-on: ubuntu-latest\n    steps:\n      - run: exit 0",
                true,
            ),
            (
                "runs-on: ubuntu-latest\n    continue-on-error: false\n    steps:\n      - run: exit 0\n        continue-on-error: false",
                true,
            ),
            (
                "runs-on: ubuntu-latest\n    continue-on-error: true\n    steps:\n      - run: exit 1",
                false,
            ),
            (
                "runs-on: ubuntu-latest\n    steps:\n      - run: exit 1\n        continue-on-error: true",
                false,
            ),
            (
                "runs-on: ubuntu-latest\n    steps:\n      - run: exit 1\n        continue-on-error: '${{ matrix.experimental }}'",
                false,
            ),
            ("uses: team/repo/.github/workflows/hidden.yml@trunk", false),
        ] {
            let file = json!({"path":path,"type":"file","encoding":"base64","content":base64::engine::general_purpose::STANDARD.encode(format!("on: push\njobs:\n  test:\n    {job}\n"))});
            assert_eq!(
                push_workflow(path, &file, Some("trunk")).is_ok(),
                admitted,
                "{job}"
            );
        }
    }

    #[test]
    fn workflow_admission_rejects_conditional_jobs_and_steps() {
        let path = ".github/workflows/ci.yaml";
        for job in [
            "if: false\n    runs-on: ubuntu-latest\n    steps:\n      - run: exit 0",
            "if: github.ref == 'refs/heads/trunk'\n    runs-on: ubuntu-latest\n    steps:\n      - run: exit 0",
            "runs-on: ubuntu-latest\n    steps:\n      - run: exit 0\n        if: false",
            "runs-on: ubuntu-latest\n    steps:\n      - run: exit 0\n        if: matrix.system == 'x86_64-linux'",
            "runs-on: ubuntu-latest\n    steps:\n      - run: exit 0\n        if: true",
        ] {
            let file = json!({"path":path,"type":"file","encoding":"base64","content":base64::engine::general_purpose::STANDARD.encode(format!("on: push\njobs:\n  test:\n    {job}\n"))});
            assert!(
                push_workflow(path, &file, Some("maintenance/candidate"))
                    .unwrap_err()
                    .to_string()
                    .contains("conditional jobs or steps"),
                "{job}"
            );
        }
    }

    #[test]
    fn original_admission_requires_exact_source_app_attempt_and_complete_jobs() {
        let revision = "a".repeat(40);
        let run = json!({"id":42,"repository":{"id":2},"head_repository":{"id":2},"event":"push","head_sha":revision,"head_branch":"maintenance/test","path":".github/workflows/ci.yaml","run_attempt":1,"check_suite_id":5,"status":"completed","conclusion":"success"});
        let suite = json!({"id":5,"app":{"id":777},"head_sha":revision});
        let jobs = json!({"total_count":1,"jobs":[{"id":8,"run_id":42,"run_attempt":1,"head_sha":revision,"name":"test","status":"completed","conclusion":"success","steps":[{"number":1,"status":"completed","conclusion":"success"}]}]});
        let admit = |r: &Value, j: &Value, s: &Value| {
            admit_run(
                (2, 777),
                (
                    &revision,
                    Some("maintenance/test"),
                    ".github/workflows/ci.yaml",
                ),
                r,
                j,
                s,
                &PushSteps::default(),
            )
        };
        assert!(admit(&run, &jobs, &suite).unwrap());
        for steps in [Value::Null, json!({}), json!([])] {
            let mut changed = jobs.clone();
            changed["jobs"][0]["steps"] = steps;
            assert!(admit(&run, &changed, &suite).is_err());
        }
        let mut changed = jobs.clone();
        changed["jobs"][0].as_object_mut().unwrap().remove("steps");
        assert!(admit(&run, &changed, &suite).is_err());
        for conclusion in ["skipped", "cancelled", "failure", "neutral"] {
            let mut changed = jobs.clone();
            changed["jobs"][0]["steps"][0]["conclusion"] = json!(conclusion);
            assert!(admit(&run, &changed, &suite).is_err());
        }
        for (key, value) in [
            ("head_sha", json!("b".repeat(40))),
            ("run_attempt", json!(2)),
            ("head_branch", json!("trunk")),
            ("event", json!("pull_request")),
            ("conclusion", json!("cancelled")),
        ] {
            let mut changed = run.clone();
            changed[key] = value;
            assert!(admit(&changed, &jobs, &suite).is_err(), "{key}");
        }
        let mut changed = suite.clone();
        changed["app"]["id"] = json!(123);
        assert!(admit(&run, &jobs, &changed).is_err());
        for conclusion in ["skipped", "cancelled", "failure", "neutral"] {
            let mut changed = jobs.clone();
            changed["jobs"][0]["conclusion"] = json!(conclusion);
            assert!(admit(&run, &changed, &suite).is_err());
        }
        assert!(admit(&run, &json!({"total_count":0,"jobs":[]}), &suite).is_err());
        let mut pending = run;
        pending["status"] = json!("in_progress");
        pending["conclusion"] = Value::Null;
        assert!(!admit(&pending, &jobs, &suite).unwrap());
    }
}
