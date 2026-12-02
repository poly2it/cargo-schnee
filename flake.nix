{
  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
    treefmt-nix = {
      url = "github:numtide/treefmt-nix";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs = { self, nixpkgs, rust-overlay, treefmt-nix }:
    let
      systems = [ "x86_64-linux" "aarch64-linux" "x86_64-darwin" "aarch64-darwin" ];
      forAllSystems = f: nixpkgs.lib.genAttrs systems f;

      mkSystem = system:
        let
          overlays = [ (import rust-overlay) ];
          pkgs = import nixpkgs { inherit system overlays; };

          # Pin to a specific stable Rust that matches the cargo crate version
          rustToolchain = pkgs.rust-bin.stable.latest.default.override {
            extensions = [ "rust-src" "rust-analyzer" ];
            targets = [ "aarch64-unknown-linux-gnu" ];
          };

          # Cross-compilation linker for aarch64
          crossCC = pkgs.pkgsCross.aarch64-multiplatform.stdenv.cc;

          # Build-only toolchain (no rust-src/rust-analyzer)
          rustBuild = pkgs.rust-bin.stable.latest.default;

          # Toolchain with clippy + rustfmt for CI checks
          rustCheck = pkgs.rust-bin.stable.latest.default.override {
            extensions = [ "clippy" "rustfmt" ];
          };

          rustPlatform = pkgs.makeRustPlatform {
            cargo = rustBuild;
            rustc = rustBuild;
          };

          rustCheckPlatform = pkgs.makeRustPlatform {
            cargo = rustCheck;
            rustc = rustCheck;
          };

          treefmtEval = treefmt-nix.lib.evalModule pkgs ./treefmt.nix;

          cargo-schnee-dev = pkgs.writeShellScriptBin "cargo-schnee" ''
            exec cargo run --manifest-path "''${CARGO_SCHNEE_ROOT:-.}/Cargo.toml" -- "$@"
          '';

          # Only include files needed to build cargo-schnee, so that changes to
          # examples/ or other non-source files don't trigger a rebuild.
          src = pkgs.lib.fileset.toSource {
            root = ./.;
            fileset = pkgs.lib.fileset.unions [
              ./Cargo.toml
              ./Cargo.lock
              ./src
            ];
          };

          commonBuildArgs = {
            pname = "cargo-schnee";
            version = "0.1.0";
            inherit src;
            cargoLock.lockFile = ./Cargo.lock;
            nativeBuildInputs = with pkgs; [ pkg-config ];
            buildInputs = with pkgs; [ openssl curl libgit2 libssh2 zlib sqlite ];
            LIBGIT2_NO_VENDOR = "1";
            LIBSSH2_SYS_USE_PKG_CONFIG = "1";
          };

        in {
          formatter = treefmtEval.config.build.wrapper;

          packages.default = rustPlatform.buildRustPackage commonBuildArgs;

          checks = {
            build = self.packages.${system}.default;

            test = rustPlatform.buildRustPackage (commonBuildArgs // {
              doCheck = true;
            });

            clippy = rustCheckPlatform.buildRustPackage (commonBuildArgs // {
              pname = "cargo-schnee-clippy";
              nativeBuildInputs = commonBuildArgs.nativeBuildInputs ++ [ pkgs.clippy-sarif ];
              buildPhase = ''
                cargo clippy -- -D warnings
              '';
              installPhase = ''
                mkdir -p $out
              '';
              doCheck = false;
            });

            formatting = treefmtEval.config.build.check self;

            # A build script's pkg-config finds a module whose `.pc` file a
            # build input propagates, under `share/pkgconfig`.
            pkg-config-propagated =
              let src = ./tests/fixtures/pkg-config-probe;
              in self.lib.buildPackage {
                inherit pkgs src;
                cargoLock = src + "/Cargo.lock";
                buildInputs = [ pkgs.libx11 ];
                nativeBuildInputs = [ pkgs.pkg-config ];
                env.PROBE_MODULES = "x11";
                passthruEnv = [ "PROBE_MODULES" ];
              };

            # A build script's pkg-config finds a `.pc` file under
            # `share/pkgconfig` of a build input.
            pkg-config-share =
              let src = ./tests/fixtures/pkg-config-probe;
              in self.lib.buildPackage {
                inherit pkgs src;
                cargoLock = src + "/Cargo.lock";
                buildInputs = [ pkgs.xorgproto ];
                nativeBuildInputs = [ pkgs.pkg-config ];
                env.PROBE_MODULES = "xproto";
                passthruEnv = [ "PROBE_MODULES" ];
              };

            # `cxx-build` finds a writable target directory above `OUT_DIR`.
            cxx-bridge =
              let
                src = ./tests/fixtures/cxx-bridge;
                built = self.lib.buildPackage {
                  inherit pkgs src;
                  cargoLock = src + "/Cargo.lock";
                };
              in
              pkgs.runCommand "cxx-bridge-check" { } ''
                [ "$(${built}/bin/cxx-bridge)" = 42 ]
                touch $out
              '';

            # A proc macro reads a folder outside its package that the
            # package's `extra-includes` names.
            rust-embed-folder =
              let
                src = ./tests/fixtures/rust-embed-folder;
                built = self.lib.buildPackage {
                  inherit pkgs src;
                  cargoLock = src + "/Cargo.lock";
                  package = "embedder";
                };
              in
              pkgs.runCommand "rust-embed-folder-check" { } ''
                [ "$(${built}/bin/embedder)" = "embedded from the workspace assets" ]
                touch $out
              '';

            # Installed binaries are stripped as stdenv strips them, unless
            # `dontStrip` is set, and `separateDebugInfo` keeps the debug
            # info in a `debug` output.
            strip-installed =
              let
                src = ./tests/fixtures/debug-info;
                build = extra: self.lib.buildPackage ({
                  inherit pkgs src;
                  cargoLock = src + "/Cargo.lock";
                } // extra);
                stripped = build { };
                unstripped = build { dontStrip = true; };
                separate = build { separateDebugInfo = true; };
              in
              pkgs.runCommand "strip-installed-check" { nativeBuildInputs = [ pkgs.binutils ]; } ''
                debug_sections() { readelf -S "$1" | grep -c '\.debug_info' || true; }
                [ "$(${stripped}/bin/debug-info)" = "debug-info ok" ]
                [ "$(debug_sections ${stripped}/bin/debug-info)" = 0 ]
                [ "$(debug_sections ${unstripped}/bin/debug-info)" != 0 ]
                [ "$(debug_sections ${separate}/bin/debug-info)" = 0 ]
                find ${separate.debug}/lib/debug -name '*.debug' | grep -q .
                touch $out
              '';

            # Plain cargo reads the vendor directory's config from
            # `$CARGO_HOME`, as `cargo about` or `cargo deny` would.
            vendor-config-for-cargo =
              let
                src = ./tests/fixtures/cxx-bridge;
                vendor = self.lib.vendorCargoLock {
                  inherit pkgs;
                  lockFile = src + "/Cargo.lock";
                };
              in
              pkgs.runCommand "vendor-config-for-cargo-check" {
                nativeBuildInputs = [ pkgs.cargo ];
              } ''
                export CARGO_HOME=$TMPDIR/cargo-home
                mkdir -p $CARGO_HOME
                cp ${vendor}/.cargo/config.toml $CARGO_HOME/config.toml
                cp -r ${src} work
                chmod -R u+w work
                cd work
                cargo metadata --offline --format-version 1 > /dev/null
                touch $out
              '';

            # A build script runs a tool listed only in `nativeBuildInputs`.
            native-build-input-tool =
              let src = ./tests/fixtures/native-tool;
              in self.lib.buildPackage {
                inherit pkgs src;
                cargoLock = src + "/Cargo.lock";
                nativeBuildInputs = [ pkgs.hello ];
              };

            # A linker and the rustflags that `.cargo/config.toml` sets for
            # the target reach every linking unit together, with the tools
            # of `nativeBuildInputs` that the linker driver runs.
            config-linker =
              let
                src = ./tests/fixtures/config-linker;
                built = self.lib.buildPackage {
                  inherit pkgs src;
                  cargoLock = src + "/Cargo.lock";
                  nativeBuildInputs = [ pkgs.llvmPackages.clang pkgs.mold ];
                };
              in
              pkgs.runCommand "config-linker-check" { nativeBuildInputs = [ pkgs.binutils ]; } ''
                [ "$(${built}/bin/config-linker)" = "config-linker ok" ]
                readelf -p .comment ${built}/bin/config-linker | tee comment
                grep -q mold comment
                touch $out
              '';

            # A unit that links takes only the tools its link names, so a
            # tool added to `nativeBuildInputs` leaves its derivation alone.
            link-tool-inputs =
              let
                src = ./tests/fixtures/link-tool-inputs;
                build = tools: self.lib.buildPackage {
                  inherit pkgs src;
                  cargoLock = src + "/Cargo.lock";
                  nativeBuildInputs = [ pkgs.llvmPackages.clang pkgs.mold ] ++ tools;
                };
                plain = build [ ];
                extended = build [ pkgs.hello ];
              in
              pkgs.runCommand "link-tool-inputs-check" { } ''
                [ "$(${plain}/bin/link-tool-inputs)" = "link-tool-inputs ok" ]
                cat ${plain.planner}/plan.txt ${extended.planner}/plan.txt
                cmp ${plain.planner}/plan.txt ${extended.planner}/plan.txt
                touch $out
              '';

            # Test binaries that share a target name all run.
            test-package-same-name =
              let
                src = ./tests/fixtures/test-name-collision;
                tests = self.lib.testPackage {
                  inherit pkgs src;
                  cargoLock = src + "/Cargo.lock";
                  package = "dup";
                  testRunnerSetup = pkgs.writeText "markers" ''
                    mkdir -p "$SCHNEE_AUX_DIR"
                    export TEST_MARKER_DIR="$SCHNEE_AUX_DIR"
                  '';
                };
              in
              pkgs.runCommand "test-package-same-name-check" { } ''
                for marker in lib bin integration; do
                  [ -e ${tests}/schnee-aux/$marker ] || {
                    echo "the $marker tests did not run" >&2
                    exit 1
                  }
                done
                touch $out
              '';

            # Every unit sees the variables upstream Cargo gives it.
            env-parity = import ./tests/env-parity.nix { inherit self pkgs; };

            # A test runs in its package's directory with the variables
            # `cargo test` gives it, and with a writable
            # `CARGO_TARGET_TMPDIR`.
            test-package-runtime-env =
              let
                src = ./tests/fixtures/test-runtime-env;
              in
              self.lib.testPackage {
                inherit pkgs src;
                cargoLock = src + "/Cargo.lock";
                package = "member";
              };

            # A package that `cargoExtraArgs` adds to the call is planned as
            # well, so the unitSetup scoping keeps the rules that name it.
            unit-setup-extra-package =
              let
                src = ./examples/build-package;
                built = self.lib.buildPackage {
                  inherit pkgs src;
                  cargoLock = src + "/Cargo.lock";
                  package = "greeter";
                  cargoExtraArgs = [ "--package=formatter" ];
                  unitSetup = [{
                    package = "formatter";
                    script = pkgs.writeText "formatter-setup" "export FORMATTER_SETUP=1";
                  }];
                };
                plannerScript = builtins.elemAt built.passthru.planner.drvAttrs.args 1;
              in
              assert pkgs.lib.hasInfix "formatter-setup" plannerScript;
              pkgs.runCommand "unit-setup-extra-package-check" { } "touch $out";

            # Runs the cargo wrapper with `echo` in place of cargo-schnee, so
            # the check sees exactly the arguments each override forwards.
            cargo-wrapper =
              let
                wrapper = self.lib.makeCargoWrapper {
                  inherit pkgs;
                  cargo = "${pkgs.coreutils}/bin/false";
                  overrides = builtins.mapAttrs
                    (_: o: o // { command = "echo"; setup = ""; postRun = ""; })
                    (self.lib.cargoOverrides { inherit pkgs; });
                };
                expect = cmd: want: ''
                  got=$(${wrapper}/bin/cargo ${cmd} 2>&1)
                  if [ "$got" != ${pkgs.lib.escapeShellArg want} ]; then
                    echo "cargo ${cmd}: forwarded '$got', expected '${want}'"
                    exit 1
                  fi
                '';
              in
              pkgs.runCommand "cargo-wrapper-check" { } ''
                ${expect "build -vv -p a" "-vv -p a"}
                ${expect "test --verbose -p a" "--verbose -p a"}
                ${expect "clippy -v --all-targets -p a -- -D warnings" "-v --all-targets -p a -- -D warnings"}
                ${expect "test -p a -- --test-threads=1" "-p a -- --test-threads=1"}
                touch $out
              '';
          };

          devShells.default = pkgs.mkShell {
            buildInputs = with pkgs; [
              rustToolchain
              crossCC
              pkg-config
              openssl
              curl
              libgit2
              libssh2
              zlib
              sqlite
              cargo-schnee-dev
            ];

            # Needed for cargo crate's libgit2/openssl deps
            PKG_CONFIG_PATH = "${pkgs.openssl.dev}/lib/pkgconfig";
            LIBGIT2_NO_VENDOR = "1";
            LIBSSH2_SYS_USE_PKG_CONFIG = "1";
            CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER = "${crossCC}/bin/aarch64-unknown-linux-gnu-gcc";

            # Required for dynamic derivation builds
            NIX_CONFIG = "extra-experimental-features = nix-command flakes pipe-operators ca-derivations dynamic-derivations recursive-nix";

            shellHook = ''
              export CARGO_SCHNEE_ROOT="$PWD"
            '';
          };
        };

    in
    {
      lib.buildPackage = import ./nix/buildPackage.nix { inherit self; };
      lib.buildDoc = import ./nix/buildDoc.nix { inherit self; };
      lib.testPackage = import ./nix/testPackage.nix { inherit self; };
      lib.clippyPackage = import ./nix/clippyPackage.nix { inherit self; };
      lib.unitGraph = import ./nix/unitGraph.nix { inherit self; };
      lib.makeCargoWrapper = import ./nix/makeCargoWrapper.nix;
      lib.vendorCargoLock = import ./nix/vendorCargoLock.nix;

      lib.cargoOverrides = { pkgs }:
        let cargoSchnee = self.packages.${pkgs.stdenv.hostPlatform.system}.default;
            schneeSetup = ''
              if [ -n "''${cargoDeps:-}" ]; then
                args+=(--vendor-dir "$cargoDeps")
              fi
              export HOME=''${HOME:-$(mktemp -d)}
            '';
            # Cargo's target selection flags, which every compiling
            # subcommand except `run` and `doc` takes.
            targetArgs = [ "--bin" "--test" "--example" "--bench" ];
            targetBoolArgs = [ "--lib" "--bins" "--tests" "--examples" "--benches" "--all-targets" ];
        in {
          check = {
            command = "${cargoSchnee}/bin/cargo-schnee schnee check";
            forwardArgs = [ "--manifest-path" "--target" "--profile" "-p" "--package" "--exclude" "--features" ] ++ targetArgs;
            boolArgs = [ "--no-default-features" ] ++ targetBoolArgs;
            setup = schneeSetup;
          };
          build = {
            command = "${cargoSchnee}/bin/cargo-schnee schnee build";
            forwardArgs = [ "--manifest-path" "--target" "--profile" "-p" "--package" "--exclude" "--features" ] ++ targetArgs;
            boolArgs = [ "--no-default-features" ] ++ targetBoolArgs;
            setup = schneeSetup;
            postRun = ''
              if [ -n "$__target" ]; then
                __pdir="debug"
                if [ -n "$__profile" ]; then
                  case "$__profile" in
                    dev) __pdir="debug" ;;
                    *) __pdir="$__profile" ;;
                  esac
                else
                  for _a in "''${args[@]}"; do
                    [ "$_a" = "--release" ] && __pdir="release"
                  done
                fi
                if [ -d "target/$__pdir" ] && [ ! -e "target/$__target/$__pdir" ]; then
                  mkdir -p "target/$__target"
                  ln -sfn "../$__pdir" "target/$__target/$__pdir"
                fi
              fi
            '';
          };
          run = {
            command = "${cargoSchnee}/bin/cargo-schnee schnee run";
            forwardArgs = [ "--manifest-path" "--target" "--profile" "-p" "--package" "--exclude" "--features" "--bin" ];
            boolArgs = [ "--no-default-features" ];
            setup = schneeSetup;
          };
          test = {
            command = "${cargoSchnee}/bin/cargo-schnee schnee test";
            forwardArgs = [ "--manifest-path" "--target" "--profile" "-p" "--package" "--exclude" "--features" ] ++ targetArgs;
            boolArgs = [ "--no-default-features" ] ++ targetBoolArgs;
            setup = schneeSetup;
          };
          clippy = {
            command = "${cargoSchnee}/bin/cargo-schnee schnee clippy";
            forwardArgs = [ "--manifest-path" "--target" "--profile" "-p" "--package" "--exclude" "--features" ] ++ targetArgs;
            boolArgs = [ "--no-default-features" "--no-deps" ] ++ targetBoolArgs;
            setup = schneeSetup;
          };
          bench = {
            command = "${cargoSchnee}/bin/cargo-schnee schnee bench";
            forwardArgs = [ "--manifest-path" "--target" "--profile" "-p" "--package" "--exclude" "--features" ] ++ targetArgs;
            boolArgs = [ "--no-default-features" ] ++ targetBoolArgs;
            setup = schneeSetup;
          };
          doc = {
            command = "${cargoSchnee}/bin/cargo-schnee schnee doc";
            forwardArgs = [ "--manifest-path" "--target" "--profile" "-p" "--package" "--exclude" "--features" ];
            boolArgs = [ "--no-default-features" "--no-deps" "--document-private-items" ];
            setup = schneeSetup;
          };
        };

      formatter = forAllSystems (system: (mkSystem system).formatter);
      packages = forAllSystems (system: (mkSystem system).packages);
      checks = forAllSystems (system: (mkSystem system).checks);
      devShells = forAllSystems (system: (mkSystem system).devShells);
    };
}
