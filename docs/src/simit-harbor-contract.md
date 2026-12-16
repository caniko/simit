# Simit–Harbor Compatibility Contract

This document specifies the versioned compatibility contract between **Simit**
(flake template renderer and consumer policy checker) and **Harbor** (the
multi-component Nix build-infrastructure superproject).

The machine-readable source of truth lives beside this specification (mirrored
byte-for-byte with Harbor's `contracts/simit-harbor.v1.*`):

- Schema: `schemas/simit-harbor-contract.v1.schema.json`
- Manifest: `schemas/simit-harbor-contract.v1.json` (mirrored at `docs/contracts/simit-harbor.v1.json`)

## Contract Profiles

Two profiles coexist during the transition from Harbor's legacy inline-component
layout to the gitlink superproject layout:

| Profile      | Version | Status         | Layout                | Pinned Revision                            | Fetch Requirement                                |
| ------------ | ------- | -------------- | --------------------- | ------------------------------------------ | ------------------------------------------------ |
| `v1-inline`  | `1`     | Active default | Inline component dirs | `7d99eb50c52d0a941e2996b97c469b32a7657ef4` | `git+https://.../harbor.git?ref=...&rev=...`     |
| `v2-gitlink` | `2`     | Target upgrade | Gitlink superproject  | `3f7aeb91a4494e195bac665cf3e76b4de8c322d7` | Same URL **plus `&submodules=1`** (no `github:`) |

`v1-inline` remains Simit's default template profile until all rollout
prerequisites pass so existing pinned consumers are not broken by an unguarded
revision bump.

## Fetch and Submodule Semantics

Starting with commit `da3ab243`, Harbor replaced inline `components/<name>`
trees with `160000` gitlink submodules declared in `.gitmodules` (16 of 17
components; `macos-sdk` remains inline because `caniko/harbor-macos-sdk-pin` is
private).

1. **Always use `git+https` with `&submodules=1` for `v2-gitlink`:**
   ```nix
   harbor.url = "git+https://github.com/caniko/harbor.git?ref=feat/harbor-monorepo-components&rev=3f7aeb91a4494e195bac665cf3e76b4de8c322d7&submodules=1";
   ```
2. **Never use `github:caniko/harbor/...` for `v2-gitlink`:** GitHub tarball
   archives omit submodule trees completely, causing evaluation to fail when
   `nix/outputs.nix` imports `../components/<name>/flake.nix`.
3. **Do not rely solely on Harbor's `inputs.self.submodules = true`:** Harbor
   declares `self.submodules = true` in its root `flake.nix`, which Nix >= 2.27
   honors when fetching `git+` inputs, but older Nix and Lix evaluators do not.
   Including `&submodules=1` explicitly ensures deterministic submodule
   materialization and records `"submodules": true` in consumer `flake.lock`
   files across evaluators.
4. **Single qualified input graph (`follows`):** Under `v2-gitlink`, consumer
   flakes follow Harbor's shared inputs (`harbor/nixpkgs`,
   `harbor/nixpkgs-darwin`, `harbor/rust-overlay`, `harbor/crane`,
   `harbor/flake-utils`, `harbor/treefmt-nix`, `harbor/git-hooks`) rather than
   floating independent copies or inverting `harbor.inputs.nixpkgs.follows`.

## Supported Harbor Component APIs

Consumers consume Harbor through its namespaced `lib` outputs rather than
standalone component flakes:

- Core & cross-cutting: `harbor.lib.core`, `harbor.lib.docs`,
  `harbor.lib.pins.macosSdk` (and in `v2-gitlink`: `harbor.lib.tooling`,
  `harbor.lib.lsp`)
- Language ecosystems: `harbor.lib.rust`, `harbor.lib.python`,
  `harbor.lib.javascript`, `harbor.lib.go`, `harbor.lib.android`,
  `harbor.lib.tex`, `harbor.lib.game` (`v2-gitlink`)
- Domain infrastructure: `harbor.lib.database`, `harbor.lib.cad`,
  `harbor.lib.llm`, `harbor.lib.blockchain.{evm,solana,ntt}`
- Transitional adapters: `harbor.legacy.{harbor-meta,meta-harbor,harbor-rs,rs-harbor,harbor-py,py-harbor,harbor-android}` (plus `harbor-js` in `v2-gitlink`)

## Rust and Python Toolchain Interfaces

### Rust (`harbor.lib.rust`)

- **Required entry points:** `mkToolchain`, `mkCross`, `mkCrossPackages`,
  `mkDevShell`, `mkDevShells`, `mkDocsShell`, `mkBuildCachePolicy`.
- **Profiles:** `"stable"` (`1.98.1`) and `"nightly"` (`nightly-2026-09-15` in
  `v1-inline`, `nightly-2026-10-11` with `profile = "minimal"` and explicit
  `clippy` in `v2-gitlink`).
- **MSRV manifest:** generated flakes write `rust-toolchain-msrv.toml` and pass
  `toolchainFile = ./rust-toolchain-msrv.toml` to `mkToolchain`.
- **Overlay ownership:** `v1-inline` asserts `pkgs ? rust-bin` on consumer
  `pkgs`; `v2-gitlink` resolves through Harbor's own `rust-overlay` on
  `pkgs.buildPackages` (with a `rustBin` escape hatch).
- **Cross targets:** `native`, `aarch64-linux`, `windows`,
  `x86_64-linux-musl`, `aarch64-linux-musl`, `darwin-x86_64`,
  `darwin-aarch64`, plus `windows-aarch64` (`v2-gitlink`).

### Python (`harbor.lib.python`)

- **Required entry points:** `mkPkgs`, `mkUvDevShell`, `mkUvDevShells`,
  `mkUvAppPackage`, `mkUvCheckEnv`, `forAllSystems`, `forPackageSystems`,
  `allSystems`, `packageSystems`.
- **Systems:** `packageSystems` is `["x86_64-linux", "aarch64-darwin"]`.
  `allSystems` narrowed from `nixpkgs.lib.systems.flakeExposed` (`v1-inline`)
  to `["x86_64-linux", "aarch64-linux", "x86_64-darwin", "aarch64-darwin"]`
  (`v2-gitlink`).
- **Runtime isolation:** `v1-inline` sets global `LD_LIBRARY_PATH` in
  `mkUvDevShell`; `v2-gitlink` replaces it with a scoped `harbor-python-runtime`
  wrapper (`passthru.{runtime, venvPython}`) and forbids passing both `runtime`
  and `baseLibs`/`extraLibs`.

## Formatter and CI Integration Entry Points

- **Treefmt modules:** `harbor.treefmtModules` exports `core-nix`, `core-toml`,
  `rust-rust`, `python-python`, `javascript-javascript`, plus `core-markdown`,
  `core-shell`, and `core-svg` in `v2-gitlink`.
- **Nightly rustfmt binding:** Rust flakes bind
  `fmtToolchain = harbor.lib.rust.mkToolchain {inherit pkgs; toolchainProfile = "nightly";};`
  and pass `rustfmtPackage = fmtToolchain.rustToolchain` into
  `import ./nix/treefmt.nix`.
- **Pre-commit hooks:** `git-hooks.lib.${system}.run` invokes
  `import ./nix/pre-commit.nix` with `treefmtWrapper = treefmtEval.config.build.wrapper`.
- **Required consumer flake outputs:** `formatter`, `checks.formatting`,
  `packages.default`, `devShells.default`, plus Rust checks
  (`checks.{default,clippy,fmt}`) or Python checks
  (`checks.{flake-eval,offline-tests,typecheck}`), and local apps
  (`apps.{local-check-fast,local-check-release,local-release-deploy}`).
- **Harbor qualification checks:** `checks.<system>.component-<name>`,
  `checks.<system>.formatting`, and in `v2-gitlink`
  `checks.<system>.{template-contract,bootstrap-inputs,harbor-modules,harbor-lsp}`.
- **Binary cache:** `https://attic.candee.baby/canix` with public key
  `canix:lPzPzKrmYqW5Rxa5r0uQWvCqD3S5nx0h2eCy7XD5JM8=`.

## Breaking-Change Rules and Deprecation Window

1. Any change to fetch/submodule semantics, component namespaces, supported
   systems, or toolchain/formatter/CI contracts requires a new major
   `contract_version` profile and a corresponding entry in `breaking_changes`.
2. Simit must never bump `harbor_rev` across a layout boundary without enforcing
   the new profile's fetch syntax (`&submodules=1`) and input `follows` graph.
3. Both the current default profile and the replacement profile must be
   supported concurrently during rollout.
4. A deprecated profile remains supported for at least **2 Simit minor releases
   and 60 calendar days** after the replacement profile becomes the active
   default, and may be removed only after fleet consumers have been audited and
   migrated.

## Simit Upgrade Path

- Existing `simit::render::flake::{files, files_with_components, cross_template, python_files}`
  entry points continue to target `HarborContractVersion::V1Inline` so existing
  pinned consumers remain unaffected.
- Explicit contract-versioned renderers
  (`files_with_components_for_contract`, `cross_template_for_contract`,
  `python_files_for_contract`) render `HarborContractVersion::V2Gitlink` with
  `&submodules=1` and Harbor-aligned `follows` bindings.
- `audit_flake_harbor_contract`, `audit_harbor_input_url`, and
  `upgrade_harbor_input` guard consumers against unsafe revision bumps that omit
  `&submodules=1` or use the `github:` tarball fetcher.
