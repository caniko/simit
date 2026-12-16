//! Versioned Simit–Harbor compatibility contract loader, validator, and
//! consumer flake audit/upgrade guards.

use std::collections::BTreeMap;
use std::sync::OnceLock;

use anyhow::{Context, Result, bail};
use rnix::ast::{Attr, AttrSet, Entry, Expr, HasEntry};
use serde::{Deserialize, Serialize};
use url::Url;

use super::{CANIX_CACHE_KEY, CANIX_CACHE_URL, HARBOR_REV, unparen};

/// Raw machine-readable Simit–Harbor compatibility contract manifest.
pub const HARBOR_CONTRACT_JSON: &str =
    include_str!("../../../schemas/simit-harbor-contract.v1.json");

/// Raw JSON Schema governing [`HARBOR_CONTRACT_JSON`].
pub const HARBOR_CONTRACT_SCHEMA_JSON: &str =
    include_str!("../../../schemas/simit-harbor-contract.v1.schema.json");

/// Exact Harbor gitlink superproject revision qualified by the `v2-gitlink`
/// contract profile. Requires `&submodules=1` on every `git+` consumer input.
pub const HARBOR_GITLINK_REV: &str = "3f7aeb91a4494e195bac665cf3e76b4de8c322d7";

/// Harbor branch carrying the monorepo superproject component layout.
pub const HARBOR_REF: &str = "feat/harbor-monorepo-components";

const HARBOR_REPO_URL: &str = "https://github.com/caniko/harbor.git";

/// Versioned Simit–Harbor compatibility profile selectable by template
/// renderers and upgrade guards.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum HarborContractVersion {
    /// Legacy inline-component revision (`7d99eb50...`). Active default so
    /// existing pinned consumers remain unaffected during rollout.
    #[default]
    V1Inline,
    /// Target gitlink-superproject revision (`3f7aeb91...`) requiring
    /// `&submodules=1` and Harbor-aligned input `follows`.
    V2Gitlink,
}

impl HarborContractVersion {
    pub const fn profile_key(self) -> &'static str {
        match self {
            Self::V1Inline => "v1-inline",
            Self::V2Gitlink => "v2-gitlink",
        }
    }

    pub const fn contract_version(self) -> u32 {
        match self {
            Self::V1Inline => 1,
            Self::V2Gitlink => 2,
        }
    }

    pub const fn harbor_rev(self) -> &'static str {
        match self {
            Self::V1Inline => HARBOR_REV,
            Self::V2Gitlink => HARBOR_GITLINK_REV,
        }
    }

    pub const fn requires_submodules(self) -> bool {
        match self {
            Self::V1Inline => false,
            Self::V2Gitlink => true,
        }
    }

    /// Canonical Nix flake input URL required by this contract profile.
    pub fn input_url(self) -> String {
        if self.requires_submodules() {
            format!(
                "git+{HARBOR_REPO_URL}?ref={HARBOR_REF}&rev={}&submodules=1",
                self.harbor_rev()
            )
        } else {
            format!(
                "git+{HARBOR_REPO_URL}?ref={HARBOR_REF}&rev={}",
                self.harbor_rev()
            )
        }
    }

    pub fn from_profile_name(name: &str) -> Result<Self> {
        match name {
            "v1-inline" | "v1" => Ok(Self::V1Inline),
            "v2-gitlink" | "v2" => Ok(Self::V2Gitlink),
            other => bail!(
                "unknown Simit-Harbor contract profile `{other}` (expected `v1-inline` or `v2-gitlink`)"
            ),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarborContract {
    pub schema_version: String,
    pub contract_id: String,
    pub active_default_profile: String,
    pub target_profile: String,
    pub profiles: HarborContractProfiles,
    pub breaking_changes: Vec<HarborBreakingChange>,
    pub consumer_prerequisites: Vec<HarborPrerequisite>,
    pub compatibility_policy: HarborCompatibilityPolicy,
}

impl HarborContract {
    pub const fn profile(&self, version: HarborContractVersion) -> &HarborProfile {
        match version {
            HarborContractVersion::V1Inline => &self.profiles.v1_inline,
            HarborContractVersion::V2Gitlink => &self.profiles.v2_gitlink,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarborContractProfiles {
    #[serde(rename = "v1-inline")]
    pub v1_inline: HarborProfile,
    #[serde(rename = "v2-gitlink")]
    pub v2_gitlink: HarborProfile,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarborProfile {
    pub contract_version: u32,
    pub status: String,
    pub layout: String,
    pub harbor_repository: String,
    pub harbor_ref: String,
    pub harbor_rev: String,
    pub nar_hash: Option<String>,
    pub fetch: HarborFetchRequirements,
    pub components: HarborComponentCatalog,
    pub toolchains: HarborToolchains,
    pub formatter: HarborFormatterContract,
    pub ci_integration: HarborCiIntegrationContract,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarborFetchRequirements {
    pub scheme: String,
    pub requires_submodules: bool,
    pub submodule_query_param: Option<String>,
    pub self_submodules_declared: bool,
    pub min_nix_for_self_submodules: Option<String>,
    pub forbidden_fetchers: Vec<String>,
    pub required_input_url: String,
    pub recommended_follows: BTreeMap<String, String>,
    pub rust_follows: BTreeMap<String, String>,
    pub python_follows: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarborComponentCatalog {
    pub namespaces: BTreeMap<String, String>,
    pub gitlink_components: Vec<String>,
    pub inline_components: Vec<String>,
    pub legacy_aliases: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarborToolchains {
    pub rust: HarborRustToolchain,
    pub python: HarborPythonToolchain,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarborRustToolchain {
    pub lib_namespace: String,
    pub required_apis: Vec<String>,
    pub optional_apis: Vec<String>,
    pub profiles: Vec<String>,
    pub pinned_channels: BTreeMap<String, String>,
    pub msrv_manifest_file: String,
    pub requires_consumer_rust_overlay: bool,
    pub supported_cross_targets: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarborPythonToolchain {
    pub lib_namespace: String,
    pub required_apis: Vec<String>,
    pub optional_apis: Vec<String>,
    pub all_systems_contract: serde_json::Value,
    pub package_systems: Vec<String>,
    pub runtime_isolation: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarborFormatterContract {
    pub treefmt_module_output: String,
    pub exported_treefmt_modules: Vec<String>,
    pub nightly_rustfmt_binding: String,
    pub eval_entry_point: String,
    pub pre_commit_entry_point: String,
    pub required_flake_outputs: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarborCiIntegrationContract {
    pub harbor_qualification_checks: Vec<String>,
    pub consumer_rust_checks: Vec<String>,
    pub consumer_python_checks: Vec<String>,
    pub consumer_local_apps: Vec<String>,
    pub monorepo_manifest: String,
    pub cache_substituter: String,
    pub cache_public_key: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarborBreakingChange {
    pub id: String,
    pub severity: String,
    pub area: String,
    pub summary: String,
    pub v1_behavior: String,
    pub v2_behavior: String,
    pub mitigation: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarborPrerequisite {
    pub id: String,
    pub owner: String,
    pub summary: String,
    pub verification: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarborCompatibilityPolicy {
    pub versioning_rules: Vec<String>,
    pub breaking_change_rules: Vec<String>,
    pub deprecation_window: HarborDeprecationWindow,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarborDeprecationWindow {
    pub minimum_simit_minor_releases: u32,
    pub minimum_calendar_days: u32,
    pub dual_profile_support_required: bool,
    pub removal_prerequisites: Vec<String>,
}

/// Parsed classification of a single `inputs.harbor.url` entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HarborInputAudit {
    pub url: String,
    pub rev: Option<String>,
    pub git_ref: Option<String>,
    pub submodules_enabled: bool,
    pub detected_version: Option<HarborContractVersion>,
}

/// Structured audit report for a consumer `flake.nix` against the Simit–Harbor
/// compatibility contract.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HarborFlakeAudit {
    pub inputs: Vec<HarborInputAudit>,
    pub errors: Vec<String>,
    pub warnings: Vec<String>,
}

impl HarborFlakeAudit {
    pub fn is_valid(&self) -> bool {
        self.errors.is_empty()
    }
}

/// Return the embedded, validated Simit–Harbor compatibility contract.
pub fn harbor_contract() -> &'static HarborContract {
    static CONTRACT: OnceLock<HarborContract> = OnceLock::new();
    CONTRACT.get_or_init(|| {
        let contract: HarborContract = serde_json::from_str(HARBOR_CONTRACT_JSON)
            .expect("embedded Simit-Harbor compatibility contract must be valid JSON");
        validate_contract(&contract)
            .expect("embedded Simit-Harbor compatibility contract must satisfy invariants");
        contract
    })
}

/// Verify internal consistency and policy invariants of a [`HarborContract`].
pub fn validate_contract(contract: &HarborContract) -> Result<()> {
    if contract.schema_version != "1" {
        bail!(
            "unsupported Simit-Harbor contract schema_version `{}`",
            contract.schema_version
        );
    }
    if contract.contract_id != "simit-harbor-compatibility" {
        bail!(
            "unexpected Simit-Harbor contract_id `{}`",
            contract.contract_id
        );
    }
    let _ = HarborContractVersion::from_profile_name(&contract.active_default_profile)?;
    let _ = HarborContractVersion::from_profile_name(&contract.target_profile)?;

    validate_profile(
        &contract.profiles.v1_inline,
        HarborContractVersion::V1Inline,
    )?;
    validate_profile(
        &contract.profiles.v2_gitlink,
        HarborContractVersion::V2Gitlink,
    )?;

    if contract.breaking_changes.is_empty() {
        bail!("contract must document breaking changes between profiles");
    }
    if !contract
        .breaking_changes
        .iter()
        .any(|change| change.area == "fetch" && change.severity == "breaking")
    {
        bail!("contract must record the breaking submodule fetch transition");
    }
    if contract.consumer_prerequisites.is_empty() {
        bail!("contract must declare consumer rollout prerequisites");
    }
    let window = &contract.compatibility_policy.deprecation_window;
    if window.minimum_simit_minor_releases < 2 || window.minimum_calendar_days < 60 {
        bail!("deprecation window must be at least 2 minor releases and 60 calendar days");
    }
    if !window.dual_profile_support_required {
        bail!("deprecation policy must require dual-profile support during rollout");
    }
    Ok(())
}

fn validate_profile(profile: &HarborProfile, expected: HarborContractVersion) -> Result<()> {
    if profile.contract_version != expected.contract_version() {
        bail!(
            "profile {} has contract_version {}, expected {}",
            expected.profile_key(),
            profile.contract_version,
            expected.contract_version()
        );
    }
    if !is_sha1_hex(&profile.harbor_rev) {
        bail!(
            "profile {} harbor_rev `{}` must be a 40-character lowercase hex SHA",
            expected.profile_key(),
            profile.harbor_rev
        );
    }
    if profile.harbor_rev != expected.harbor_rev() {
        bail!(
            "profile {} harbor_rev `{}` drifted from compiled constant `{}`",
            expected.profile_key(),
            profile.harbor_rev,
            expected.harbor_rev()
        );
    }
    let expected_url = expected.input_url();
    if profile.fetch.required_input_url != expected_url {
        bail!(
            "profile {} required_input_url `{}` drifted from `{expected_url}`",
            expected.profile_key(),
            profile.fetch.required_input_url
        );
    }
    if profile.fetch.requires_submodules != expected.requires_submodules() {
        bail!(
            "profile {} requires_submodules mismatch",
            expected.profile_key()
        );
    }
    if expected.requires_submodules() {
        if profile.layout != "gitlink-superproject" {
            bail!("v2-gitlink profile layout must be `gitlink-superproject`");
        }
        if profile.fetch.submodule_query_param.as_deref() != Some("submodules=1") {
            bail!("v2-gitlink profile must declare submodule_query_param = `submodules=1`");
        }
        if !profile
            .fetch
            .forbidden_fetchers
            .iter()
            .any(|f| f == "github:")
        {
            bail!("v2-gitlink profile must forbid the `github:` tarball fetcher");
        }
        if profile.components.gitlink_components.is_empty() {
            bail!("v2-gitlink profile must enumerate gitlink components");
        }
    } else if profile.layout != "inline" {
        bail!("v1-inline profile layout must be `inline`");
    }

    for api in [
        "mkToolchain",
        "mkCross",
        "mkCrossPackages",
        "mkDevShell",
        "mkDevShells",
    ] {
        if !profile
            .toolchains
            .rust
            .required_apis
            .iter()
            .any(|entry| entry == api)
        {
            bail!(
                "profile {} missing required Rust API `{api}`",
                expected.profile_key()
            );
        }
    }
    for api in [
        "mkPkgs",
        "mkUvDevShell",
        "mkUvAppPackage",
        "mkUvCheckEnv",
        "forAllSystems",
        "forPackageSystems",
    ] {
        if !profile
            .toolchains
            .python
            .required_apis
            .iter()
            .any(|entry| entry == api)
        {
            bail!(
                "profile {} missing required Python API `{api}`",
                expected.profile_key()
            );
        }
    }
    if profile.ci_integration.cache_substituter != CANIX_CACHE_URL
        || profile.ci_integration.cache_public_key != CANIX_CACHE_KEY
    {
        bail!(
            "profile {} Attic cache metadata drifted from Simit constants",
            expected.profile_key()
        );
    }
    validate_harbor_input_for_version(&profile.fetch.required_input_url, expected)?;
    Ok(())
}

fn is_sha1_hex(value: &str) -> bool {
    value.len() == 40
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

/// Audit a single Nix flake input URL targeting Harbor.
///
/// Rejects `github:` tarball URLs (which omit git submodules) and rejects the
/// `v2-gitlink` revision if `submodules=1` is missing.
pub fn audit_harbor_input_url(url: &str) -> Result<HarborInputAudit> {
    let trimmed = url.trim();
    if trimmed.starts_with("github:") {
        bail!(
            "Harbor input `{trimmed}` uses the `github:` tarball fetcher, which omits gitlink submodules; use `git+https://github.com/caniko/harbor.git?ref={HARBOR_REF}&rev=...&submodules=1`"
        );
    }
    let Some(stripped) = trimmed.strip_prefix("git+") else {
        bail!("Harbor input `{trimmed}` must use a `git+` flake fetcher (e.g. `git+https://...`)");
    };
    let parsed = Url::parse(stripped)
        .with_context(|| format!("invalid git+ URL for Harbor input `{trimmed}`"))?;
    if !is_canonical_harbor_repo(&parsed) {
        bail!(
            "Harbor input `{trimmed}` does not target the canonical Harbor repository `https://github.com/caniko/harbor.git`"
        );
    }
    let mut rev = None;
    let mut git_ref = None;
    let mut submodules = None;
    for (key, value) in parsed.query_pairs() {
        match key.as_ref() {
            "rev" => rev = Some(value.into_owned()),
            "ref" => git_ref = Some(value.into_owned()),
            "submodules" => submodules = Some(value.into_owned()),
            _ => {}
        }
    }
    let submodules_enabled = matches!(submodules.as_deref(), Some("1" | "true"));
    let detected_version = match rev.as_deref() {
        Some(HARBOR_REV) => Some(HarborContractVersion::V1Inline),
        Some(HARBOR_GITLINK_REV) => {
            if !submodules_enabled {
                bail!(
                    "Harbor gitlink superproject revision `{HARBOR_GITLINK_REV}` requires `&submodules=1` in `{trimmed}`; omitting it breaks component flake imports"
                );
            }
            Some(HarborContractVersion::V2Gitlink)
        }
        Some(_) if submodules_enabled => Some(HarborContractVersion::V2Gitlink),
        _ => None,
    };
    Ok(HarborInputAudit {
        url: trimmed.to_owned(),
        rev,
        git_ref,
        submodules_enabled,
        detected_version,
    })
}

fn is_canonical_harbor_repo(parsed: &Url) -> bool {
    if !matches!(parsed.scheme(), "https" | "ssh") {
        return false;
    }
    let Some(host) = parsed.host_str() else {
        return false;
    };
    if !host.eq_ignore_ascii_case("github.com") {
        return false;
    }
    let path = parsed.path().trim_end_matches('/');
    path.eq_ignore_ascii_case("/caniko/harbor.git") || path.eq_ignore_ascii_case("/caniko/harbor")
}

/// Enforce that a Harbor input URL satisfies a specific [`HarborContractVersion`].
pub fn validate_harbor_input_for_version(url: &str, version: HarborContractVersion) -> Result<()> {
    let audit = audit_harbor_input_url(url)?;
    match version {
        HarborContractVersion::V1Inline => {
            if audit.rev.as_deref() != Some(HARBOR_REV) {
                bail!(
                    "Harbor input `{url}` does not pin the v1-inline revision `{HARBOR_REV}` (found {:?})",
                    audit.rev
                );
            }
        }
        HarborContractVersion::V2Gitlink => {
            if !audit.submodules_enabled {
                bail!(
                    "v2-gitlink Harbor input `{url}` must include `&submodules=1` to materialize gitlink components"
                );
            }
            if audit.rev.as_deref() == Some(HARBOR_REV) {
                bail!(
                    "v2-gitlink Harbor input `{url}` still pins the legacy inline revision `{HARBOR_REV}`; upgrade to `{HARBOR_GITLINK_REV}`"
                );
            }
            if audit.rev.as_deref() != Some(HARBOR_GITLINK_REV) {
                bail!(
                    "v2-gitlink Harbor input `{url}` does not pin the contracted superproject revision `{HARBOR_GITLINK_REV}` (found {:?})",
                    audit.rev
                );
            }
        }
    }
    Ok(())
}

/// Inspect a `flake.nix` document against the Simit–Harbor compatibility
/// contract.
pub fn audit_flake_harbor_contract(flake_content: &str) -> HarborFlakeAudit {
    let urls = extract_harbor_input_urls(flake_content);
    let mut inputs = Vec::new();
    let mut errors = Vec::new();
    let mut warnings = Vec::new();

    if urls.is_empty() {
        errors.push("flake.nix does not declare a `harbor` flake input URL".to_owned());
        return HarborFlakeAudit {
            inputs,
            errors,
            warnings,
        };
    }

    for url in urls {
        match audit_harbor_input_url(&url) {
            Ok(audit) => {
                if audit.detected_version == Some(HarborContractVersion::V1Inline) {
                    warnings.push(format!(
                        "harbor input pins legacy v1-inline revision `{HARBOR_REV}`; upgrade to v2-gitlink (`{HARBOR_GITLINK_REV}` with `&submodules=1`) when ready"
                    ));
                } else if audit.detected_version.is_none() && !audit.submodules_enabled {
                    errors.push(format!(
                        "harbor input `{url}` targets a non-v1 revision without `&submodules=1`; gitlink superproject revisions require `&submodules=1`"
                    ));
                }
                inputs.push(audit);
            }
            Err(err) => errors.push(err.to_string()),
        }
    }

    if flake_content.contains("inputs.nixpkgs.follows = \"nixpkgs\"")
        && inputs
            .iter()
            .any(|input| input.detected_version == Some(HarborContractVersion::V2Gitlink))
    {
        warnings.push(
            "v2-gitlink flake overrides `harbor.inputs.nixpkgs.follows = \"nixpkgs\"`; prefer `nixpkgs.follows = \"harbor/nixpkgs\"` to stay on Harbor's qualified lock graph".to_owned(),
        );
    }

    HarborFlakeAudit {
        inputs,
        errors,
        warnings,
    }
}

/// Upgrade a flake's Harbor input declaration to the target contract profile
/// without silently omitting `&submodules=1`.
pub fn upgrade_harbor_input(flake_content: &str, target: HarborContractVersion) -> Result<String> {
    let mut occurrences = extract_harbor_input_url_occurrences(flake_content);
    if occurrences.is_empty() {
        bail!("cannot upgrade Harbor input: no `inputs.harbor` URL found in flake.nix");
    }
    let replacement = format!("\"{}\"", target.input_url());
    // Replace parsed AST URL ranges from end to start so earlier byte offsets stay valid
    // and matching text in comments or unrelated inputs is never touched.
    occurrences.sort_by_key(|occ| std::cmp::Reverse(occ.range.start));
    let mut updated = flake_content.to_owned();
    for occ in occurrences {
        updated.replace_range(occ.range, &replacement);
    }
    // Validate the resulting flake against the requested target profile so an
    // upgrade can never produce a broken gitlink URL without `&submodules=1`.
    let resulting_urls = extract_harbor_input_urls(&updated);
    for url in &resulting_urls {
        validate_harbor_input_for_version(url, target)?;
    }
    Ok(updated)
}

struct HarborUrlOccurrence {
    url: String,
    range: std::ops::Range<usize>,
}

/// Extract string-literal URLs assigned to `inputs.harbor.url` or
/// `inputs.harbor = { url = "..."; }` using `rnix` AST parsing.
pub(super) fn extract_harbor_input_urls(flake_content: &str) -> Vec<String> {
    extract_harbor_input_url_occurrences(flake_content)
        .into_iter()
        .map(|occ| occ.url)
        .collect()
}

fn extract_harbor_input_url_occurrences(flake_content: &str) -> Vec<HarborUrlOccurrence> {
    let parsed = rnix::Root::parse(flake_content);
    let Some(root_expr) = parsed.tree().expr().and_then(unparen) else {
        return Vec::new();
    };
    let Expr::AttrSet(root_set) = root_expr else {
        return Vec::new();
    };
    let mut urls = Vec::new();
    collect_harbor_urls_from_root(&root_set, &mut urls);
    urls
}
fn collect_harbor_urls_from_root(root_set: &AttrSet, urls: &mut Vec<HarborUrlOccurrence>) {
    for entry in root_set.entries() {
        let Entry::AttrpathValue(value) = entry else {
            continue;
        };
        let Some(path) = value.attrpath() else {
            continue;
        };
        let attrs: Vec<String> = path
            .attrs()
            .filter_map(|attr| match attr {
                Attr::Ident(ident) => Some(ident.to_string()),
                Attr::Str(string) => string_literal(&Expr::Str(string)),
                Attr::Dynamic(_) => None,
            })
            .collect();
        let Some(expr) = value.value().and_then(unparen) else {
            continue;
        };
        match attrs.as_slice() {
            [inputs_key] if inputs_key == "inputs" => {
                if let Expr::AttrSet(inputs_set) = expr {
                    collect_harbor_urls_from_inputs(&inputs_set, urls);
                }
            }
            [inputs_key, harbor_key] if inputs_key == "inputs" && harbor_key == "harbor" => {
                if let Expr::AttrSet(harbor_set) = expr {
                    collect_url_from_harbor_set(&harbor_set, urls);
                }
            }
            [inputs_key, harbor_key, url_key]
                if inputs_key == "inputs" && harbor_key == "harbor" && url_key == "url" =>
            {
                if let Some(occ) = string_literal_occurrence(&expr) {
                    urls.push(occ);
                }
            }
            _ => {}
        }
    }
}

fn collect_harbor_urls_from_inputs(inputs_set: &AttrSet, urls: &mut Vec<HarborUrlOccurrence>) {
    for entry in inputs_set.entries() {
        let Entry::AttrpathValue(value) = entry else {
            continue;
        };
        let Some(path) = value.attrpath() else {
            continue;
        };
        let attrs: Vec<String> = path
            .attrs()
            .filter_map(|attr| match attr {
                Attr::Ident(ident) => Some(ident.to_string()),
                Attr::Str(string) => string_literal(&Expr::Str(string)),
                Attr::Dynamic(_) => None,
            })
            .collect();
        let Some(expr) = value.value().and_then(unparen) else {
            continue;
        };
        match attrs.as_slice() {
            [harbor_key] if harbor_key == "harbor" => {
                if let Expr::AttrSet(harbor_set) = expr {
                    collect_url_from_harbor_set(&harbor_set, urls);
                }
            }
            [harbor_key, url_key] if harbor_key == "harbor" && url_key == "url" => {
                if let Some(occ) = string_literal_occurrence(&expr) {
                    urls.push(occ);
                }
            }
            _ => {}
        }
    }
}

fn collect_url_from_harbor_set(harbor_set: &AttrSet, urls: &mut Vec<HarborUrlOccurrence>) {
    for entry in harbor_set.entries() {
        let Entry::AttrpathValue(value) = entry else {
            continue;
        };
        let Some(path) = value.attrpath() else {
            continue;
        };
        let mut attrs = path.attrs();
        let Some(Attr::Ident(ident)) = attrs.next() else {
            continue;
        };
        if ident.to_string() == "url"
            && attrs.next().is_none()
            && let Some(expr) = value.value().and_then(unparen)
            && let Some(occ) = string_literal_occurrence(&expr)
        {
            urls.push(occ);
        }
    }
}

fn string_literal_occurrence(expr: &Expr) -> Option<HarborUrlOccurrence> {
    let url = string_literal(expr)?;
    let range = ast_text_range(expr);
    Some(HarborUrlOccurrence { url, range })
}

fn ast_text_range(node: &impl rnix::ast::AstNode) -> std::ops::Range<usize> {
    let range = node.syntax().text_range();
    usize::from(range.start())..usize::from(range.end())
}

fn string_literal(expr: &Expr) -> Option<String> {
    let Expr::Str(string) = expr else {
        return None;
    };
    let raw = string.to_string();
    if raw.contains("${") {
        return None;
    }
    raw.strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .map(str::to_owned)
}
