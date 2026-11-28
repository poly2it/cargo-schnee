# Vendors `lockFile` the way `lib.buildPackage` does for `cargoLock`. Builds
# that share a lockfile should bind the result once and pass it as `cargoDeps`,
# because each `cargoLock` build vendors the lockfile again.
#
# Registry crates come from nixpkgs' `importCargoLock`. Git crates do not,
# because `importCargoLock` copies only a git crate's own directory out of the
# checkout, while Cargo builds it inside the whole repository and a build
# script may read files elsewhere in it. Each git repository is therefore
# vendored once per commit as a whole checkout, and the farm links each crate
# to its directory inside that checkout.
{
  pkgs,
  lockFile,
  # Hashes keyed `"<name>-<version>"` for git dependencies that should be
  # fixed-output fetches. One hash covers every crate of its repository.
  outputHashes ? {},
  # Fetch modes keyed by git URL as `Cargo.lock` spells it, each `"shallow"`
  # or `"all-refs"`. A repository whose server refuses a shallow fetch of an
  # unadvertised commit needs `"all-refs"`.
  gitFetchModes ? {},
}:

let
  inherit (pkgs) lib;

  lock = builtins.fromTOML (builtins.readFile lockFile);
  lockVersion = lock.version or 2;
  packages = builtins.filter (p: p ? source) (lock.package or []);

  # The commit after `#` is absent from a source key in `.cargo/config.toml`.
  parseGit = source:
    let
      parts = builtins.match ''git\+([^?#]+)(\?(rev|tag|branch)=([^#]*))?(#(.*))?'' source;
    in
    if parts == null then null else {
      url = builtins.elemAt parts 0;
      type = builtins.elemAt parts 2;
      value = builtins.elemAt parts 3;
      rev = builtins.elemAt parts 5;
    };

  isGit = p: lib.hasPrefix "git+" p.source;
  gitPackages = builtins.filter isGit packages;
  registryPackages = builtins.filter (p: !isGit p) packages;

  # `importCargoLock` reads only these fields, so the registry half of the
  # lock is rendered from them. Lockfile v1 keeps checksums under
  # `[metadata]`, which is folded into each package here.
  checksumOf = p:
    p.checksum or lock.metadata."checksum ${p.name} ${p.version} (${p.source})" or null;
  registryLock = lib.concatMapStrings (p: ''
    [[package]]
    name = ${builtins.toJSON p.name}
    version = ${builtins.toJSON p.version}
    source = ${builtins.toJSON p.source}
    ${lib.optionalString (checksumOf p != null) "checksum = ${builtins.toJSON (checksumOf p)}"}

  '') registryPackages;

  registryVendor = pkgs.rustPlatform.importCargoLock {
    lockFileContents = "version = ${toString lockVersion}\n\n"
      + (if registryPackages == [] then "package = []\n" else registryLock);
    # crates.io rejects the `curl` User-Agent that `fetchurl` sends, see
    # rust-lang/crates.io#13482. `static.crates.io` serves the same archives
    # at the same paths without that check, so recorded hashes still match.
    extraRegistries = {
      "https://github.com/rust-lang/crates.io-index" =
        "https://static.crates.io/crates";
    };
  };

  nameVersion = p: "${p.name}-${p.version}";

  repoKey = p: let g = parseGit p.source; in "${g.url}#${g.rev}";
  repos = builtins.groupBy repoKey gitPackages;

  # A server that speaks Git protocol v2 sends any commit it has, so a
  # shallow fetch by commit works unless the server falls back to v0.
  fetchMode = url: gitFetchModes.${url} or "shallow";

  gitUrls = lib.unique (map (p: (parseGit p.source).url) gitPackages);
  unusedModes = lib.subtractLists gitUrls (builtins.attrNames gitFetchModes);
  invalidModes = lib.filterAttrs (_: m: m != "shallow" && m != "all-refs") gitFetchModes;

  unusedHashes = lib.subtractLists (map nameVersion gitPackages) (builtins.attrNames outputHashes);

  replaceWorkspaceValues = pkgs.writers.writePython3 "replace-workspace-values" {
    libraries = with pkgs.python3Packages; [ tomli tomli-w ];
    flakeIgnore = [ "E501" "W503" ];
  } (builtins.readFile (pkgs.path + "/pkgs/build-support/rust/replace-workspace-values.py"));

  # The checkout of one repository at one commit, with each crate the lock
  # takes from it made readable as a directory source: workspace values
  # inlined into its manifest, and an empty checksum file. Its `crates`
  # output links `<name>-<version>` to the crate's directory in `out`.
  vendorRepo = crates:
    let
      git = parseGit (builtins.head crates).source;
      hashes = lib.filter (h: h != null) (map (p: outputHashes.${nameVersion p} or null) crates);
      tree =
        if hashes != [] then
          pkgs.fetchgit {
            inherit (git) url rev;
            sha256 = builtins.head hashes;
          }
        else
          # See "Git dependencies" in the README.
          builtins.fetchGit ({
            inherit (git) url rev;
            submodules = true;
          } // (if fetchMode git.url == "shallow" then { shallow = true; } else { allRefs = true; }));
      repoName = lib.removeSuffix ".git" (baseNameOf git.url);
    in
    pkgs.runCommand "${repoName}-${builtins.substring 0 12 git.rev}" {
      outputs = [ "out" "crates" ];
      nativeBuildInputs = [ pkgs.cargo pkgs.jq ];
    } ''
      tree=${tree}
      cp -rL "$tree" "$out"
      chmod -R u+w "$out"
      mkdir "$crates"

      # Cargo finds a package by name in the workspace a manifest belongs
      # to. A repository without a root manifest, or whose root workspace
      # does not list the package, is searched manifest by manifest.
      manifests=$( (test -f "$tree/Cargo.toml" && echo "$tree/Cargo.toml"); find "$tree" -name Cargo.toml -not -path "$tree/Cargo.toml" | sort)
      locate() {
        local manifest found
        for manifest in $manifests; do
          found=$(cargo metadata --format-version 1 --no-deps --manifest-path "$manifest" 2>/dev/null \
            | jq -r --arg name "$1" '.workspace_root as $root | .packages[] | select(.name == $name) | "\(.manifest_path) \($root)"' \
            | head -n 1) || true
          if [ -n "$found" ]; then
            echo "$found"
            return
          fi
        done
        echo "Cannot find crate '$1' in $tree" >&2
        exit 1
      }

      ${lib.concatMapStrings (p: ''
        found=$(locate ${lib.escapeShellArg p.name})
        read -r manifest root <<< "$found"
        dir=$(dirname "''${manifest#$tree/}")
        echo "Found ${p.name} at $dir"
        if grep -q workspace "$out/$dir/Cargo.toml"; then
          ${replaceWorkspaceValues} "$out/$dir/Cargo.toml" "$root/Cargo.toml"
        fi
        printf '{"files":{},"package":null}' > "$out/$dir/.cargo-checksum.json"
        ln -s "$out/$dir" "$crates"/${lib.escapeShellArg (nameVersion p)}
      '') crates}
    '';

  vendoredRepos = lib.mapAttrsToList (_: crates: { inherit crates; drv = vendorRepo crates; }) repos;

  # The `[source]` entry that redirects one git source to the farm. The
  # `?rev=`, `?tag=` or `?branch=` value is percent-encoded from lockfile v4
  # on, and Cargo matches the decoded value.
  sourceConfig = source:
    let
      git = parseGit source;
      decoded = "$(printf '%b' ${lib.escapeShellArg (builtins.replaceStrings [ "%" ] [ "\\x" ] git.value)})";
      entry = [ "" ''[source."${source}"]'' ''git = "${git.url}"'' ]
        ++ lib.optional (git.type != null)
          ''${git.type} = "${if lockVersion >= 4 then decoded else git.value}"''
        ++ [ ''replace-with = "vendored-sources"'' ];
    in ''
      cat >> $out/.cargo/config.toml <<EOF
      ${lib.concatLines entry}EOF
    '';
  gitSources = lib.unique (map (p: lib.head (lib.splitString "#" p.source)) gitPackages);

  # crates.io is `crates-io`, so its index takes no block of its own, which
  # Cargo would reject as a second definition of `crates-io`.
  cratesIo = "registry+https://github.com/rust-lang/crates.io-index";
  otherRegistries = lib.unique (map (p: lib.removePrefix "registry+" p.source)
    (builtins.filter (p: p.source != cratesIo) registryPackages));
  registryConfig = lib.concatMapStrings (registry: ''

    [source."${registry}"]
    registry = "${registry}"
    replace-with = "vendored-sources"
  '') otherRegistries;
in

assert lib.assertMsg (invalidModes == {}) ''
  gitFetchModes sets ${lib.concatStringsSep ", " (builtins.attrNames invalidModes)} to a mode other than "shallow" or "all-refs".
'';
assert lib.assertMsg (unusedModes == []) ''
  gitFetchModes names ${lib.concatStringsSep ", " unusedModes}, but the lock has no git dependency from that URL.
'';
assert lib.assertMsg (unusedHashes == []) ''
  outputHashes names ${lib.concatStringsSep ", " unusedHashes}, but the lock has no such git dependency.
'';

pkgs.runCommand "cargo-vendor-dir" {
  passthru = {
    inherit lockFile;
    gitFetchModes = lib.genAttrs gitUrls fetchMode;
  };
} ''
  mkdir -p $out/.cargo
  ln -s ${lockFile} $out/Cargo.lock
  # The directory is absolute, so the config also works copied to
  # `$CARGO_HOME`, as a tool that runs cargo over these sources needs it.
  cat > $out/.cargo/config.toml <<EOF
  [source.crates-io]
  replace-with = "vendored-sources"

  [source.vendored-sources]
  directory = "$out"
  ${registryConfig}EOF
  for entry in ${registryVendor}/*; do
    [ "$(basename "$entry")" = Cargo.lock ] || cp -P "$entry" $out/
  done
  ${lib.concatMapStrings ({ crates, drv }: lib.concatMapStrings (p: ''
    ln -s "$(readlink ${drv.crates}/${lib.escapeShellArg (nameVersion p)})" $out/${lib.escapeShellArg (nameVersion p)}
  '') crates) vendoredRepos}
  ${lib.concatMapStrings sourceConfig gitSources}
''
