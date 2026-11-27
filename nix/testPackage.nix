# lib.testPackage — first-class test API for cargo-schnee.
#
# Builds the test binaries for a single package (by default) via the
# same dyn-derivation pipeline `lib.buildPackage` uses, then executes
# them in a downstream `runCommand` whose `$out` is a pass marker.
# Concurrent test invocations share recursive-nix-free realisation
# semantics with their build counterparts — no slot inversion.
{ self }:

{
  pkgs,
  package ? null,
  # Test scope.  Default is `["--package" package]` when `package` is
  # set, else `[]`.  Matches the previous testPackage API.
  testScope ? null,
  # Extra args appended to the cargo-schnee subcommand.  Use for
  # `--lib`, `--features X`, etc.
  cargoTestExtraArgs ? [],
  # Args passed to each test binary at run time.  Use for
  # `--test-threads=1`, `--nocapture`, filtering, etc.
  testRunnerArgs ? [],
  # Store path of a shell script sourced in the runner before the first
  # test binary executes, under the unit setup script contract: its
  # exports persist into every test binary, an EXIT trap it sets fires
  # after the last binary exits (a defined shutdown point for
  # daemonised helpers), and SCHNEE_AUX_DIR names $out/schnee-aux for
  # auxiliary output.  A nonzero exit fails the run with that code.
  testRunnerSetup ? null,
  ...
}@args:

let
  inherit (pkgs) lib;

  defaultScope = if package != null then [ "--package" package ] else [];
  effectiveScope = if testScope != null then testScope else defaultScope;
  cargoArgs = effectiveScope ++ cargoTestExtraArgs;

  # Dedup forwarded args; some consumers' test wrappers prepend
  # commonArgs.cargoExtraArgs onto cargoTestExtraArgs in their wrapper,
  # so without dedup `--no-default-features` (and friends) end up
  # listed twice and cargo-schnee's clap rejects duplicates.  Order-
  # preserving so positional pairs like `--features X` are intact.
  dedup = xs:
    builtins.foldl' (acc: x: if lib.elem x acc then acc else acc ++ [ x ])
      [] xs;

  forwarded = removeAttrs args [
    "testScope" "cargoTestExtraArgs" "testRunnerArgs" "testRunnerSetup"
  ];

  built = self.lib.buildPackage (forwarded // {
    inherit package;
    intent = "test";
    cargoExtraArgs = dedup ((args.cargoExtraArgs or []) ++ cargoArgs);
  });

  runnerArgsStr = lib.escapeShellArgs testRunnerArgs;

  src = args.src;

in
  pkgs.runCommand "${built.name}-result" {
    inherit built src;
    passthru = { inherit built; };
  } ''
    set -euo pipefail
    mkdir -p $out

    ${lib.optionalString (testRunnerSetup != null) ''
      # Runner setup hook: sourced (not executed) so exports persist
      # into the test binaries and an EXIT trap fires after the last
      # binary exits.  $out exists; SCHNEE_AUX_DIR is the runner's
      # auxiliary output channel.
      export SCHNEE_AUX_DIR=$out/schnee-aux
      . ${testRunnerSetup}
    ''}
    # Cargo runs a test in its package's directory with the variables
    # `cargo test` sets, which the test's own unit recorded under
    # `share/schnee-test`. The source is copied so the directory is
    # writable, as a checkout is. A test binary bakes in
    # `/proc/self/fd/1000` as `CARGO_MANIFEST_DIR` and `/proc/self/fd/1001`
    # as `CARGO_TARGET_TMPDIR`, so the package directory and a writable
    # scratch directory are opened on those descriptors.
    work="$TMPDIR/schnee-src"
    cp -r --no-preserve=mode "$src/." "$work"
    mkdir -p "$TMPDIR/schnee-target-tmp"
    found=0
    for bin in "$built"/bin/*; do
      [ -x "$bin" ] || continue
      found=1
      name="$(basename "$bin")"
      meta="$built/share/schnee-test/$name"
      dir="$work"
      vars=()
      if [ -f "$meta.dir" ]; then dir="$work/$(cat "$meta.dir")"; fi
      if [ -f "$meta.env" ]; then mapfile -d "" vars < "$meta.env"; fi
      echo "Running $name..."
      (
        cd "$dir"
        exec 1000<"$dir" 1001<"$TMPDIR/schnee-target-tmp"
        exec env "''${vars[@]}" "$bin" ${runnerArgsStr}
      )
    done

    if [ "$found" = 0 ]; then
      echo "no test binaries found in $built/bin" >&2
      exit 1
    fi

    touch $out/ok
  ''
