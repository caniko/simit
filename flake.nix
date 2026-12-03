{
  description = "Semver-aware git commit helper for Rust projects";

  inputs = {
    # harbor ships its components as submodules, so the input must fetch them.
    harbor.url = "git+https://github.com/caniko/harbor.git?ref=feat/harbor-monorepo-components&rev=9c7e7efb0196d644322d388e0fcce7ec4dea2077&submodules=1";

    nixpkgs.follows = "harbor/nixpkgs";
    rust-overlay.follows = "harbor/rust-overlay";
    crane.follows = "harbor/crane";
    flake-utils.url = "github:numtide/flake-utils";
    treefmt-nix = {
      url = "github:numtide/treefmt-nix";
      inputs.nixpkgs.follows = "nixpkgs";
    };
    git-hooks = {
      url = "github:cachix/git-hooks.nix";
      inputs.nixpkgs.follows = "nixpkgs";
    };
    # Consume the exact locally and hosted-qualified static-site/library repair.
    plinth = {
      url = "git+https://github.com/caniko/plinth.git?ref=migrate/harbor-combined-20261012-features&rev=534dfa6dd6217db97b7ccd313501120a3c34d912";
      inputs.nixpkgs.follows = "nixpkgs";
    };
    advisory-db = {
      url = "github:rustsec/advisory-db";
      flake = false;
    };
  };

  outputs = {
    self,
    advisory-db,
    nixpkgs,
    harbor,
    plinth,
    flake-utils,
    rust-overlay,
    treefmt-nix,
    git-hooks,
    ...
  }:
  # The pinned nixpkgs has retired Intel macOS.
    flake-utils.lib.eachSystem (builtins.filter (system: system != "x86_64-darwin") flake-utils.lib.defaultSystems) (system: let
      pkgs = import nixpkgs {
        inherit system;
        overlays = [(import rust-overlay)];
      };

      toolchain = harbor.lib.rust.mkToolchain {
        inherit pkgs;
        toolchainProfile = "nightly";
      };
      inherit (toolchain) craneLib;
      cross = harbor.lib.rust.mkCross {inherit pkgs system;};
      actionlint = pkgs.callPackage ./nix/actionlint.nix {};
      simitVersion = (builtins.fromTOML (builtins.readFile ./Cargo.toml)).package.version;
      # `nix run github:caniko/simit` is the public CLI
      # distribution path and must work on runners without canix's managed
      # sccache transport. Keep cached derivations for Simit's own checks,
      # but make the default runnable package self-contained.
      publicCraneLib =
        (harbor.lib.rust.mkToolchain {
          inherit pkgs;
          toolchainProfile = "nightly";
          cache.enable = false;
        }).craneLib;

      # Hosted CI needs the site generator without Plinth's fleet-only cache
      # transport or the full web workspace's native dependencies.
      plinthProjectArgs = {
        pname = "simit-plinth-project";
        src = plinth;
        strictDeps = true;
        cargoExtraArgs = "--locked --package plinth-project --bin plinth-project";
        doCheck = false;
      };
      plinthProject = publicCraneLib.buildPackage (plinthProjectArgs
        // {
          cargoArtifacts = publicCraneLib.buildDepsOnly plinthProjectArgs;
        });
      projectSite = import "${plinth}/nix/project-site.nix" {
        inherit pkgs plinthProject;
        inherit (pkgs) lib;
      };

      # The generator embeds the immutable action registry at compile time.
      # crane's default Cargo filter intentionally drops root JSON files, so
      # keep this one alongside the normal Cargo source set.
      src = pkgs.lib.cleanSourceWith {
        src = ./.;
        filter = path: type: let
          pathString = toString path;
        in
          (craneLib.filterCargoSources path type)
          || builtins.elem pathString (map (name: "${toString ./.}/${name}") ["README.md" "LICENSE" "CHANGELOG.md" "release-plz.toml"])
          || pkgs.lib.hasInfix "/src/review/assets/" pathString
          || pkgs.lib.hasSuffix "/src/monorepo/native_release.py" pathString
          || pkgs.lib.hasSuffix "/src/monorepo/nix_diagnostics.sh" pathString
          || pkgs.lib.hasSuffix "/src/monorepo/provision.sh" pathString
          || pkgs.lib.hasInfix "/tests/fixtures/" pathString
          || pkgs.lib.hasSuffix "/src/render/winget_submit.sh" pathString
          || pkgs.lib.hasSuffix "/src/render/ci/nix_dependencies.py" pathString
          || pkgs.lib.hasSuffix "/src/render/ci/custody.py" pathString
          || pkgs.lib.hasSuffix "/scripts" pathString
          || pkgs.lib.hasInfix "/scripts/qualify-" pathString
          || pkgs.lib.hasSuffix "/src/render/ci/custody_sealed.py" pathString
          || pkgs.lib.hasSuffix "/src/render/ci/release_plz.py" pathString
          || pkgs.lib.hasSuffix "/.simit/release-plz.py" pathString
          || pkgs.lib.hasSuffix "ci-actions.json" pathString
          || pkgs.lib.hasSuffix "/.github" pathString
          || pkgs.lib.hasSuffix "/.github/actions" pathString
          || pkgs.lib.hasSuffix "/.github/actions/nix-setup" pathString
          || pkgs.lib.hasSuffix "/.github/actions/nix-setup/action.yml" pathString
          || pkgs.lib.hasSuffix "/.github/workflows" pathString
          || pkgs.lib.hasInfix "/.github/workflows/" pathString
          || pkgs.lib.hasSuffix "/schemas" pathString
          || pkgs.lib.hasInfix "/schemas/" pathString
          || pkgs.lib.hasSuffix "/.simit" pathString
          || pkgs.lib.hasSuffix "/.simit/workflows" pathString
          || pkgs.lib.hasInfix "/.simit/workflows/" pathString;
      };

      commonArgs = {
        inherit src;
        # Compile-time trust anchors work in the sandbox and become runtime
        # closure references. Job PATH/SSL_CERT_* cannot replace these inputs.
        SIMIT_TRUSTED_GIT = "${pkgs.git}/bin/git";
        SIMIT_TRUSTED_CA_BUNDLE = "${pkgs.cacert}/etc/ssl/certs/ca-bundle.crt";
        strictDeps = true;
        cargoExtraArgs = "--all-features";
        # The publisher's license-compatible TLS backend builds OpenSSL from
        # its pinned Cargo source, including for static cross packages.
        nativeBuildInputs = [pkgs.perl];
      };

      # Generated workflows pin their simit invocations to this exact source.
      # Dirty trees have no `self.rev` and fall back to the release tag. Kept
      # out of commonArgs so dependency artifacts stay cached across commits.
      sourceRevision = pkgs.lib.optionalAttrs (self ? rev) {SIMIT_SOURCE_REVISION = self.rev;};

      cargoArtifacts = craneLib.buildDepsOnly commonArgs;
      preCommitBin = pkgs.runCommand "pre-commit-bin" {} ''
        mkdir -p $out/bin
        ln -s ${pkgs.pre-commit}/bin/pre-commit $out/bin/pre-commit
      '';

      package = craneLib.buildPackage (commonArgs
        // sourceRevision
        // {
          inherit cargoArtifacts;
          nativeBuildInputs = commonArgs.nativeBuildInputs ++ [preCommitBin];
          nativeCheckInputs = [pkgs.git pkgs.gnupg pkgs.nodejs pkgs.jq pkgs.python3 actionlint] ++ pkgs.lib.optionals pkgs.stdenv.hostPlatform.isLinux [pkgs.bubblewrap pkgs.nix pkgs.sqlite];
          # Namespace integration runs in both hosted runtime feature modes.
          # Keep the engine's non-namespace checks in package qualification.
          cargoTestExtraArgs = "-- --skip commands::projects_update::engine::tests::namespace_";
        });

      publicCargoArtifacts = publicCraneLib.buildDepsOnly commonArgs;
      publicPackage = publicCraneLib.buildPackage (commonArgs
        // sourceRevision
        // {
          cargoArtifacts = publicCargoArtifacts;
          nativeBuildInputs = commonArgs.nativeBuildInputs ++ [preCommitBin];
          nativeCheckInputs = [pkgs.git pkgs.gnupg pkgs.nodejs pkgs.jq pkgs.python3 actionlint] ++ pkgs.lib.optionals pkgs.stdenv.hostPlatform.isLinux [pkgs.bubblewrap pkgs.nix pkgs.sqlite];
          cargoTestExtraArgs = "-- --skip commands::projects_update::engine::tests::namespace_";
        });

      actionlintCheck =
        pkgs.runCommand "simit-actionlint" {
          nativeBuildInputs = [actionlint pkgs.python3];
        } ''
          python3 ${src}/tests/fixtures/actionlint-queue.py ${actionlint}/bin/actionlint
          for workflow in ${src}/.github/workflows/*.yml ${src}/.github/workflows/*.yaml; do
            [ -e "$workflow" ] || continue
            actionlint "$workflow"
          done
          touch "$out"
        '';

      staticPackages =
        if system == "x86_64-linux"
        then
          harbor.lib.rust.mkCrossPackages {
            inherit pkgs cross;
            craneLib = publicCraneLib;
            pname = "simit";
            commonArgs =
              commonArgs
              // {
                version = simitVersion;
                doCheck = false;
              };
            targets = ["x86_64-linux-musl"];
          }
        else {};

      binaryRelease =
        if system == "x86_64-linux"
        then
          harbor.lib.rust.mkBinaryRelease {
            inherit pkgs;
            pname = "simit";
            version = simitVersion;
            artifacts.x86_64-linux-musl = {
              package = staticPackages.simit-x86_64-linux-musl;
              system = "x86_64-linux";
              rustTarget = "x86_64-unknown-linux-musl";
              binutils = pkgs.pkgsStatic.stdenv.cc.bintools;
              strip = "${pkgs.pkgsStatic.stdenv.cc.bintools}/bin/x86_64-unknown-linux-musl-strip";
              readelf = "${pkgs.pkgsStatic.stdenv.cc.bintools.bintools}/bin/x86_64-unknown-linux-musl-readelf";
              binaries = ["simit"];
            };
          }
        else null;

      treefmtEval = treefmt-nix.lib.evalModule pkgs (import ./nix/treefmt.nix {rustfmtPackage = toolchain.rustToolchain;});
      pre-commit-check = git-hooks.lib.${system}.run {
        src = ./.;
        hooks = import ./nix/pre-commit.nix {
          inherit pkgs;
          treefmtWrapper = treefmtEval.config.build.wrapper;
          rustToolchain = toolchain.rustToolchain;
        };
      };

      depsCheck = publicCargoArtifacts;

      clippyCheck = publicCraneLib.cargoClippy (commonArgs
        // {
          cargoArtifacts = publicCargoArtifacts;
          cargoClippyExtraArgs = "--all-targets -- --deny warnings";
        });

      nextestCheck = publicCraneLib.cargoNextest (commonArgs
        // {
          cargoArtifacts = publicCargoArtifacts;
          nativeCheckInputs = [pkgs.git pkgs.gnupg pkgs.nodejs pkgs.jq pkgs.python3 actionlint] ++ pkgs.lib.optionals pkgs.stdenv.hostPlatform.isLinux [pkgs.bubblewrap pkgs.nix pkgs.sqlite];
          cargoNextestExtraArgs = "-E 'not test(commands::projects_update::engine::tests::namespace_)'";
        });

      docCheck = publicCraneLib.cargoDoc (commonArgs
        // {
          cargoArtifacts = publicCargoArtifacts;
          cargoDocExtraArgs = "--no-deps";
        });

      auditCheck = publicCraneLib.cargoAudit {
        inherit advisory-db src;
      };

      denyCheck = publicCraneLib.cargoDeny {
        inherit src;
      };

      custodySourceCheck = pkgs.runCommand "check-simit-custody-filtered-source" {} ''
        mkdir -p "$out"
        for relative in \
          src/render/ci/custody.py \
          src/render/ci/custody_sealed.py \
          tests/fixtures/ci-custody-contract.py \
          tests/fixtures/ci-sealed-custody-contract.py; do
          test -s "${src}/$relative"
          cmp "${src}/$relative" "${./.}/$relative"
          checksum=$(sha256sum "${src}/$relative")
          printf '%s  %s\n' "''${checksum%% *}" "$relative" >> "$out/source.sha256"
        done
        cat "$out/source.sha256"
      '';

      docs = pkgs.stdenv.mkDerivation {
        pname = "simit-docs";
        inherit (package) version;
        src = ./docs;
        nativeBuildInputs = [pkgs.mdbook];
        phases = ["buildPhase" "installPhase"];
        buildPhase = ''
          cp -r --no-preserve=mode $src docs
          mdbook build docs
        '';
        installPhase = ''
          cp -r docs/book $out
        '';
      };
      website = projectSite.mkProjectSite {
        pname = "simit-website";
        domain = "simit.tartanoglu.com";
        configPath = ./website/plinth-project.toml;
        docsPackage = docs;
      };
    in {
      packages =
        {
          default = publicPackage;
          docs = docs;
          website = website;
          site = website;
        }
        // (
          if binaryRelease != null
          then {
            simit-x86_64-linux-musl = staticPackages.simit-x86_64-linux-musl;
            release-bundle = binaryRelease.releaseBundle;
          }
          else {}
        );

      apps.deploy-pages = projectSite.mkDeployPagesApp {
        domain = "simit.tartanoglu.com";
      };
      # Simit prebuild publication on trunk (secret ATTIC_TOKEN), so consumer
      # dev shells substitute the CLI instead of compiling it.
      apps.push-flake-inputs = harbor.lib.rust.mkAtticPush {
        inherit pkgs;
        flake = ".";
        paths = [publicPackage];
        adapter = harbor.lib.rust.mkAdapter {
          attic = {
            endpoint = "https://attic.candee.baby";
            cache = "canix";
            tokenEnvVar = "ATTIC_TOKEN";
          };
        };
      };

      formatter = treefmtEval.config.build.wrapper;

      checks =
        {
          default = publicPackage;
          formatting = treefmtEval.config.build.check self;

          # Exposes the crane deps closure so atlas's post-build hook and CI
          # Attic push can cache the project dependency graph independently.
          simit-deps = depsCheck;
          simit-clippy = clippyCheck;
          simit-nextest = nextestCheck;
          simit-doc = docCheck;
          simit-audit = auditCheck;
          simit-deny = denyCheck;
          simit-custody-source = custodySourceCheck;
          simit-updater-config = let
            checked = import ./tests/updater.nix {inherit nixpkgs;};
          in
            assert checked.serviceVerified;
              pkgs.writeText "simit-updater-config.json" (builtins.toJSON checked.rendered);

          clippy = clippyCheck;
          nextest = nextestCheck;
          doc = docCheck;
          audit = auditCheck;
          deny = denyCheck;
          actionlint = actionlintCheck;
          default-package-is-publicly-buildable = assert !(publicPackage.passthru.rsHarborBuildCacheWrapped or false);
            pkgs.runCommand "check-simit-default-package-cache-policy" {} "touch $out";
        }
        // pkgs.lib.optionalAttrs (binaryRelease != null) {
          # `cargo binstall simit` fetches the published release archive instead
          # of compiling. The check renders the expected TOML from the bundle.
          binstall-metadata = harbor.lib.rust.mkBinstallCheck {
            inherit pkgs;
            bundle = binaryRelease.releaseBundle;
            cargoToml = ./Cargo.toml;
          };
        };

      devShells = {
        test = publicCraneLib.devShell {
          packages = with pkgs; [git gnupg nodejs jq python3 actionlint perl] ++ lib.optionals stdenv.hostPlatform.isLinux [bubblewrap nix sqlite];
        };
        msrv = let
          msrvToolchain = harbor.lib.rust.mkToolchain {
            inherit pkgs;
            toolchainFile = ./rust-toolchain-msrv.toml;
            withRustAnalyzer = false;
            crossTargets = [];
            cache.enable = false;
          };
        in
          (harbor.lib.rust.mkDevShells {
            inherit pkgs;
            inherit (msrvToolchain) craneLib;
            cross = harbor.lib.rust.mkCross {
              inherit pkgs system;
              enableOsxcross = false;
            };
            opencodeLsp.enable = false;
            extraEnv = {
              RUSTFLAGS = "";
              CARGO_ENCODED_RUSTFLAGS = "";
            };
          }).default;

        default = publicCraneLib.devShell {
          checks = self.checks.${system};
          packages = with pkgs;
            [
              treefmtEval.config.build.wrapper
              alejandra
              cargo-audit
              cargo-deny
              cargo-nextest
              actionlint
              git
              jq
              mdbook
              prettier
              pre-commit
              rust-analyzer
              taplo
            ]
            ++ pkgs.lib.optionals pkgs.stdenv.hostPlatform.isLinux [pkgs.bubblewrap pkgs.nix pkgs.sqlite]
            ++ pre-commit-check.enabledPackages;
          shellHook = pre-commit-check.shellHook;
        };

        docs = publicCraneLib.devShell {
          # Rustdoc needs the Rust dependency inputs, not the site generator or
          # repository hooks. Site builds retain their own Plinth dependency.
          inputsFrom = [publicCargoArtifacts];
          packages = [pkgs.mdbook];
        };
      };
    })
    // {
      lib = {
        mkReviewTools = args: import ./nix/review-tools.nix ({source = self;} // args);
        simitModule = import ./nix/simit-module.nix {lib = nixpkgs.lib;};
        mkSimitConfig = import ./nix/simit-config.nix {lib = nixpkgs.lib;};
        mkUpdateConfig = import ./nix/update-config.nix {lib = nixpkgs.lib;};
      };
      nixosModules.updater = {
        lib,
        pkgs,
        ...
      }: {
        imports = [./nix/updater.nix];
        services.simit-updater.package = lib.mkDefault self.packages.${pkgs.stdenv.hostPlatform.system}.default;
      };
    };
}
