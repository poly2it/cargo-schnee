# Builds `fixtures/env-parity` with upstream Cargo and with
# `lib.buildPackage` and `lib.testPackage`, and fails when a variable is set
# for one unit under one of them and not the other, beyond the differences
# `env-parity.py` allows.
{ self, pkgs }:
let
  inherit (pkgs) lib;
  src = ./fixtures/env-parity;
  cargoLock = src + "/Cargo.lock";
  # The release that ships the Cargo library cargo-schnee links, so both
  # sides are the same Cargo.
  rustToolchain = pkgs.rust-bin.stable."1.94.0".default;
  tools = [ rustToolchain pkgs.stdenv.cc pkgs.coreutils ];

  # Cargo runs under `env -i`, so only what Cargo sets reaches the dumps.
  upstream = pkgs.runCommand "env-parity-cargo" { } ''
    cp -r --no-preserve=mode ${src} work
    cd work
    mkdir -p $out "$TMPDIR/home"
    env -i PATH=${lib.makeBinPath tools} HOME="$TMPDIR/home" \
      cargo build --release --offline --target-dir "$TMPDIR/target" -p app
    "$TMPDIR/target/release/app" > $out/build.txt
    env -i PATH=${lib.makeBinPath tools} HOME="$TMPDIR/home" \
      ENV_PARITY_OUT=$out/test.txt \
      cargo test --release --offline --target-dir "$TMPDIR/target" -p app --test runtime
  '';

  built = self.lib.buildPackage {
    inherit pkgs src cargoLock rustToolchain;
    package = "app";
  };

  tested = self.lib.testPackage {
    inherit pkgs src cargoLock rustToolchain;
    package = "app";
    testRunnerSetup = pkgs.writeText "env-parity-runner" ''
      mkdir -p "$SCHNEE_AUX_DIR"
      export ENV_PARITY_OUT="$SCHNEE_AUX_DIR/test.txt"
    '';
  };
in
pkgs.runCommand "env-parity" { } ''
  ${built}/bin/app > build.txt
  ${pkgs.python3}/bin/python3 -I ${./env-parity.py} \
    ${upstream}/build.txt build.txt \
    ${upstream}/test.txt ${tested}/schnee-aux/test.txt
  touch $out
''
