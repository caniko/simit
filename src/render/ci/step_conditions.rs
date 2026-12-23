//! Conditional steps the generator writes, declared once. The renderer emits
//! these values and the updater's GitHub adapter proves the push outcome of
//! the same values, so the two cannot drift apart as separate string lists.

use super::github_action_ref;

/// What a generated conditional step does on an original push run whose job
/// succeeded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PushOutcome {
    /// It runs, so it must succeed.
    Runs,
    /// Its condition is false, so it must be skipped.
    Skipped,
    /// It runs on the repository's default branch and is skipped elsewhere.
    DefaultBranch,
    /// It depends on the runner environment (ARC self-hosted vs hosted fallback)
    /// or sandbox/protection state; either success or skip is valid.
    RunnerScoped,
}

/// An `if:` expression of a generated step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StepCondition {
    Always,
    NotCancelled,
    Release,
    ReleaseOutsidePullRequests,
    DefaultBranchPush,
    DefaultBranchPushOrRelease,
    DependencyDownloadFailed,
    SelfHostedRunner,
    HostedRunner,
    ProtectedEvent,
    SelfHostedSandboxedProtectedNarPublisher,
}

impl StepCondition {
    const ALL: [Self; 11] = [
        Self::Always,
        Self::NotCancelled,
        Self::Release,
        Self::ReleaseOutsidePullRequests,
        Self::DefaultBranchPush,
        Self::DefaultBranchPushOrRelease,
        Self::DependencyDownloadFailed,
        Self::SelfHostedRunner,
        Self::HostedRunner,
        Self::ProtectedEvent,
        Self::SelfHostedSandboxedProtectedNarPublisher,
    ];

    /// The bare expression, as GitHub evaluates it.
    pub const fn expression(self) -> &'static str {
        match self {
            Self::Always => "always()",
            Self::NotCancelled => "!cancelled()",
            Self::Release => "inputs.release",
            Self::ReleaseOutsidePullRequests => {
                "inputs.release && github.event_name != 'pull_request'"
            }
            Self::DefaultBranchPush => {
                "github.event_name == 'push' && github.ref == format('refs/heads/{0}', github.event.repository.default_branch)"
            }
            Self::DefaultBranchPushOrRelease => {
                "(github.event_name == 'push' && github.ref == format('refs/heads/{0}', github.event.repository.default_branch)) || (inputs.release && github.event_name != 'pull_request')"
            }
            Self::DependencyDownloadFailed => {
                "failure() && steps.simit-dependency-download.outcome == 'failure'"
            }
            Self::SelfHostedRunner => "runner.environment == 'self-hosted'",
            Self::HostedRunner => "runner.environment != 'self-hosted'",
            Self::ProtectedEvent => {
                "(github.event_name == 'push' && github.ref_protected) || (github.event_name == 'workflow_dispatch' && github.ref_protected)"
            }
            Self::SelfHostedSandboxedProtectedNarPublisher => {
                "runner.environment == 'self-hosted' && steps.canix-k8s-preflight.outputs.sandbox == 'true' && ((github.event_name == 'push' && github.ref_protected) || (github.event_name == 'workflow_dispatch' && github.ref_protected))"
            }
        }
    }

    /// The expression in `${{ }}`, the spelling most generated steps use.
    pub fn wrapped(self) -> String {
        format!("${{{{ {} }}}}", self.expression())
    }

    /// `if:` wraps a bare expression in `${{ }}` itself, so both spellings
    /// are one condition.
    pub fn parse(condition: &str) -> Option<Self> {
        let expression = condition
            .strip_prefix("${{")
            .and_then(|inner| inner.strip_suffix("}}"))
            .map_or(condition, str::trim);
        Self::ALL
            .into_iter()
            .find(|known| known.expression() == expression)
    }

    /// Inputs are absent on a push, and a job that succeeded was neither
    /// cancelled nor failed.
    pub const fn push_outcome(self) -> PushOutcome {
        match self {
            Self::Always | Self::NotCancelled => PushOutcome::Runs,
            Self::Release | Self::ReleaseOutsidePullRequests | Self::DependencyDownloadFailed => {
                PushOutcome::Skipped
            }
            Self::DefaultBranchPush | Self::DefaultBranchPushOrRelease => {
                PushOutcome::DefaultBranch
            }
            Self::SelfHostedRunner
            | Self::HostedRunner
            | Self::ProtectedEvent
            | Self::SelfHostedSandboxedProtectedNarPublisher => PushOutcome::RunnerScoped,
        }
    }

    /// Whether the step runs in every job that can succeed, whatever the
    /// event or branch: it then behaves like a step without a condition.
    pub const fn always_runs(self) -> bool {
        matches!(self, Self::Always | Self::NotCancelled)
    }
}

/// The pinned `actions/cache` sub-action (`restore` or `save`).
pub(crate) fn cache_action(action: &str) -> String {
    github_action_ref("actions/cache", "v6.1.0").replacen(
        "actions/cache@",
        &format!("actions/cache/{action}@"),
        1,
    )
}

/// Whether a step is optional: it may run or be skipped without hiding
/// qualification work. Only the generated cache save qualifies, because that
/// action can do nothing but store a cache entry, and its condition depends
/// on what earlier steps found at run time.
pub fn is_optional_step(step: &serde_yaml::Value) -> bool {
    // The rendered reference ends in a `# version` comment, which YAML drops.
    let save = cache_action("save");
    let pinned = save.split_once(" #").map_or(save.as_str(), |(pin, _)| pin);
    step.get("run").is_none()
        && step.get("uses").and_then(serde_yaml::Value::as_str) == Some(pinned)
}

/// Whether a step guarded by a `PushOutcome::RunnerScoped` condition is one of
/// the exact `canix-k8s-v1` infrastructure/setup/quarantine steps that may
/// legitimately skip depending on runner environment or sandbox state.
///
/// Arbitrary qualification steps (for example `cargo test` guarded by
/// `runner.environment == 'self-hosted'`) return `false` so admission fails
/// closed instead of accepting skipped qualification work.
pub fn is_declared_k8s_runner_scoped_step(
    condition: StepCondition,
    step: &serde_yaml::Value,
) -> bool {
    let Some(name) = step.get("name").and_then(serde_yaml::Value::as_str) else {
        return false;
    };
    let uses = step.get("uses").and_then(serde_yaml::Value::as_str);
    let run = step.get("run").and_then(serde_yaml::Value::as_str);
    let id = step.get("id").and_then(serde_yaml::Value::as_str);
    let is_project_setup_name = name == "Project setup"
        || name
            .strip_prefix("Project setup ")
            .is_some_and(|suffix| !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit()));
    match condition {
        StepCondition::SelfHostedRunner => match name {
            "ARC image preflight" => {
                id == Some("canix-k8s-preflight") && uses.is_none() && run.is_some()
            }
            "Verify ARC KVM capability" => uses.is_none() && run.is_some(),
            _ => false,
        },
        StepCondition::HostedRunner => match name {
            "Install Nix" => {
                run.is_none()
                    && uses.is_some_and(|u| {
                        u.split_once('@').is_some_and(|(_, sha)| {
                            sha.len() == 40 && sha.bytes().all(|b| b.is_ascii_hexdigit())
                        })
                    })
            }
            "Enable hosted KVM" | "Apply hosted Cargo parallelism clamp" => {
                uses.is_none() && run.is_some()
            }
            _ if is_project_setup_name => {
                uses.is_none() && run.is_some_and(super::k8s_profile::is_hosted_only_extra_setup)
            }
            _ => false,
        },
        StepCondition::ProtectedEvent => {
            name == "Publish daemonless OCI archive (skopeo copy)"
                && uses.is_none()
                && run.is_some()
        }
        StepCondition::SelfHostedSandboxedProtectedNarPublisher => match name {
            "Emit quarantined NAR output list" => uses.is_none() && run.is_some(),
            "Upload quarantined NAR output list" => {
                run.is_none()
                    && uses.is_some_and(|u| {
                        u.strip_prefix("actions/upload-artifact@")
                            .is_some_and(|sha| {
                                sha.len() == 40 && sha.bytes().all(|b| b.is_ascii_hexdigit())
                            })
                    })
            }
            _ => false,
        },
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conditions_parse_in_both_spellings_and_nothing_else() {
        for condition in StepCondition::ALL {
            assert_eq!(
                StepCondition::parse(condition.expression()),
                Some(condition)
            );
            assert_eq!(StepCondition::parse(&condition.wrapped()), Some(condition));
        }
        assert_eq!(StepCondition::parse("${{ vars.SKIP != '' }}"), None);
        assert_eq!(StepCondition::parse("always() && false"), None);
    }

    #[test]
    fn only_the_pinned_cache_save_is_optional() {
        let step = |source: &str| serde_yaml::from_str::<serde_yaml::Value>(source).unwrap();
        let save = cache_action("save");
        assert!(is_optional_step(&step(&format!(
            "if: ${{{{ steps.x.outputs.save == 'true' }}}}\nuses: {save}\n"
        ))));
        assert!(!is_optional_step(&step(&format!(
            "uses: {}\n",
            cache_action("restore")
        ))));
        assert!(!is_optional_step(&step("uses: actions/cache/save@v4\n")));
        assert!(!is_optional_step(&step("run: cargo test\n")));
    }

    #[test]
    fn runner_scoped_steps_reject_arbitrary_qualification_commands() {
        let step = |source: &str| serde_yaml::from_str::<serde_yaml::Value>(source).unwrap();
        assert!(is_declared_k8s_runner_scoped_step(
            StepCondition::SelfHostedRunner,
            &step("name: ARC image preflight\nid: canix-k8s-preflight\nrun: echo ok\n")
        ));
        assert!(is_declared_k8s_runner_scoped_step(
            StepCondition::HostedRunner,
            &step("name: Project setup 2\nrun: sudo rm -rf /opt/ghc\n")
        ));
        assert!(!is_declared_k8s_runner_scoped_step(
            StepCondition::SelfHostedRunner,
            &step("name: Run tests\nrun: cargo test\n")
        ));
        assert!(!is_declared_k8s_runner_scoped_step(
            StepCondition::HostedRunner,
            &step("name: Project setup\nrun: cargo test\n")
        ));
        assert!(!is_declared_k8s_runner_scoped_step(
            StepCondition::SelfHostedRunner,
            &step(
                "name: Install Nix\nuses: cachix/install-nix-action@0123456789abcdef0123456789abcdef01234567\n"
            )
        ));
    }
}
