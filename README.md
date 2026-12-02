<p align="center">
  <img src="docs/cargo_schnee_banner.svg" alt="cargo-schnee" width="600">
</p>

Are you tired of slow and monolithic Rust derivations? Do you wish Nix would build Rust projects more granularly? Introducing cargo-schnee, a Cargo plugin which replaces the native Cargo builder with one which builds Rust projects fully and always in Nix, with complete [content-addressed derivation](https://nixos.org/manual/nix/stable/language/advanced-attributes.html#adv-attr-__contentAddressed)-enabled translation unit isolation.


The following experimental features are required:

```
experimental-features = nix-command flakes dynamic-derivations ca-derivations recursive-nix
```

<!-- BEGIN BENCHMARK -->
## Comparative benchmark

### Just

Build of [Just](https://github.com/casey/just) version 1.40.0. The incremental change is an appended newline to `lib.rs` and `src/main.rs`.

#### Clean build

| Build system | Time | vs. cargo build |
|---|---|---|
| cargo build | 37.8s | baseline |
| cargo-schnee | 58.1s | 1.5x |
| buildRustPackage | 47.5s | 1.3x |
| **crane** | **44.5s** | **1.2x** |
| cargo2nix | 100.8s | 2.7x |
| cargo2nix (w/pregeneration) | 99.9s | 2.6x |

#### Incremental build

| Build system | Time | vs. cargo build | vs. clean |
|---|---|---|---|
| cargo build | 33.0s | baseline | 0.9x |
| **cargo-schnee** | **18.1s** | **0.5x** | **0.3x** |
| buildRustPackage | 48.1s | 1.5x | 1.0x |
| crane | 45.4s | 1.4x | 1.0x |
| cargo2nix | 31.5s | 1.0x | 0.3x |

### Build system descriptions

| System | Strategy | Incremental behavior |
|---|---|---|
| cargo build | Invokes the cargo crate to compute a build graph directly. | Invokes the cargo crate to compute which artefacts are dirty. Uses timestamps internally. |
| cargo-schnee | Invokes the cargo crate to compute a build graph directly. | Uses composite keys for build configuration updates and compilation identities for translation units. Uses content-addressed derivations everywhere. Uses Nix's dirty detection for source files. Enables granularity down to translation unit level. |
| buildRustPackage | Invokes cargo to perform a full build. | Does not have an incremental strategy, rebuilds on any source change. |
| crane | Builds are split into two phases. The first derivation builds the dependencies, which can be shared in a workspace. The second derivation builds a discrete artefact. | The dependency phase is cached when Cargo.lock is unchanged; the source phase rebuilds entirely. |
| cargo2nix | Generates Nix expressions from Cargo.lock using cargo crate for dependency resolution, then builds using Nix derivations. | Rebuilds only dirty crates from the pregenerated Nix expression. Enables granularity down to crate level. |

<details>
<summary>Methodology</summary>

- All benchmarks run in a NixOS QEMU VM with 16 GiB of RAM, 4 cores, and 30 GiB of disk. A Fresh VM disk image is created per run.
- The benchmarks are designed to not count potential overhead of building prerequisites of the build system itself. As such, toolchains, sources and `.drv` files are pre-populated via 9p host store sharing.
- Disk caches are dropped via `echo 3 > /proc/sys/vm/drop_caches` before every timed operation.
- The VM has no network access. All source tarballs and tools are pre-populated.
- For `cargo build`, the target directory is deleted before the clean build but preserved between clean and incremental to test native incrementality.
- For Nix-based systems, `nix-store --realise <drv>` is timed. The incremental build benefits from cached outputs of the clean build, since no garbage collection runs between the clean and incremental builds within the same system.
- cargo2nix requires running `cargo2nix generate` to produce a `Cargo.nix` file before builds can start. The "cargo2nix" row in the clean build table includes this generation cost; "cargo2nix (w/pregeneration)" shows the build-only time. The incremental table omits generation since it only runs once per `Cargo.lock` change.
- crane's default `cargo check` pre-pass in `buildDepsOnly` is disabled via `cargoCheckCommand = "true"`. This pre-pass adds overhead on clean builds by running two cargo passes, and only benefits subsequent pipeline steps like clippy or nextest, not the build itself. Disabling it makes crane faster, not slower. Since crane's optimisation strategy revolves caching the build dependencies, realistic usage of crane would rarely invoke the first phase or its check pre-pass.

</details>
<!-- END BENCHMARK -->

## How it works

### Pipeline overview

```mermaid
sequenceDiagram
    participant User
    participant Schnee as cargo schnee
    participant Cargo as cargo crate (library)
    participant Daemon as Nix daemon
    participant Store as nix-store --realise

    User->>Schnee: cargo schnee build

    Note over User,Store: Source preparation
    Schnee->>Schnee: cargo vendor into Nix store
    Schnee->>Schnee: project source into Nix store (NAR hash)

    Note over User,Store: Unit graph extraction
    Schnee->>Cargo: create_bcx() — extract unit graph
    Cargo-->>Schnee: unit graph (DAG of compilation units)
    Schnee->>Schnee: deduplicate units, topological sort

    Note over User,Store: Derivation construction and registration
    loop for each unit (topological order)
        Schnee->>Schnee: construct derivation JSON
        Schnee->>Schnee: serialize to ATerm
        Schnee->>Schnee: SHA-256, compute .drv store path
        alt .drv already exists in /nix/store
            Schnee->>Schnee: skip (cached)
        else new derivation
            Schnee->>Daemon: wopAddTextToStore (Unix socket)
            Daemon-->>Schnee: registered .drv path
        end
    end

    Note over User,Store: Build and output copy
    Schnee->>Store: nix-store --realise root.drv
    Store-->>Schnee: /nix/store/…-test_project
    Schnee->>User: copy outputs to target/debug/
```

### Source preparation

Dependencies are vendored through derivations whose paths follow from
`Cargo.lock`. Each crates.io package becomes a `builtin:fetchurl` fixed-output
derivation keyed on its lockfile checksum and an unpack derivation, and a
derivation named `vendor` symlinks the unpacked crates into the directory
source cargo reads. cargo-schnee computes every `.drv` path itself, registers
the missing ones and realises the farm, so a warm build finds it realised and
the store memoises it by content. A lockfile with a git or alternative-registry
package falls back to `cargo vendor` into a temporary directory and
`nix-store --add`. When running inside a Nix derivation, such as via
`buildRustPackage`, network access is unavailable, so the `--vendor-dir` flag
accepts a pre-vendored directory already in the Nix store from the outer
build's fetch phase.

The unit graph comes from a derivation as well. It runs
`cargo-schnee compute-graph` over the vendor farm and a skeleton of the
project, in which only `Cargo.toml`, `Cargo.lock` and `.cargo/config*` keep
their contents, so a source edit that adds or removes no file reuses it. This
needs `cargo-schnee` itself in the store. A binary run from `target/`
bootstraps cargo in-process on every build instead.

A successful build points `target/.schnee-roots/<profile>-<target>-<intent>`
at a GC root that keeps the sources, every unit derivation and every realised
output alive, so a garbage collection does not undo a warm build.

The project source is added to the Nix store with
`.gitignore`-aware filtering via `libgit2`. To avoid spawning `nix-store
--add` on every build, the source tree is serialized to NAR format in-process
and its store path is computed directly.

NAR is Nix's deterministic archive
format: directory entries are sorted lexicographically, strings are
length-prefixed and padded to 8-byte boundaries. The store path computation
hashes the NAR bytes with SHA-256, builds a fingerprint string containing the
hash and store prefix, hashes that fingerprint again, XOR-folds the result
from 32 bytes down to 20, and encodes it in Nix's base32 alphabet to produce
the final `/nix/store/<hash>-<name>` path. This is the same algorithm Nix
itself uses internally. If the computed path already exists in `/nix/store/`,
the subprocess is skipped entirely.

#### Git dependencies

`lib.vendorCargoLock` and `lib.buildPackage` vendor each git repository in
`Cargo.lock` once per commit, as a whole checkout with its submodules. Without
an `outputHashes` entry, `builtins.fetchGit` fetches the commit during
evaluation, because `Cargo.lock` records the commit but no content hash, and
the daemon can only fetch a fixed-output derivation whose hash is known
before the build starts. The evaluator fetches one repository at a time into
`~/.cache/nix/gitv3`, and the daemon does not report that work.

Each fetch is shallow and asks for the commit directly. A server that speaks
Git protocol v2 sends any object it has, whether or not a ref advertises it.
A server that falls back to protocol v0 refuses a commit that is not a ref's
tip, unless `uploadpack.allowReachableSHA1InWant` is set, see
[NixOS/nix#11012](https://github.com/NixOS/nix/issues/11012). A server falls
back when it runs Git older than 2.18, when its web server does not pass the
`Git-Protocol` header to `git http-backend` as `GIT_PROTOCOL`, or when it
serves only the dumb HTTP protocol. The evaluation then fails with this error:

```text
error: Server does not allow request for unadvertised object <commit>
```

Nix cannot retry a failed fetch within one evaluation, so such a repository
needs an `allRefs` fetch, which downloads every ref and its history.
`gitFetchModes` selects it, keyed by the repository's URL as `Cargo.lock`
spells it:

```nix
cargo-schnee.lib.buildPackage {
  inherit pkgs src;
  cargoLock = ./Cargo.lock;
  gitFetchModes."https://git.example.com/team/crate" = "all-refs";
}
```

Nix 2.35 fetches every submodule with all its refs, whatever the parent's
mode.

An `outputHashes` entry, keyed `"<name>-<version>"` for any crate of the
repository, turns its fetch into a fixed-output derivation. The daemon then
runs the fetch in parallel with other builds and reports it, and a binary
cache can serve the checkout.

Hash-free fetching in the daemon needs a content address that follows from
the commit itself, which
[NixOS/nix#16727](https://github.com/NixOS/nix/issues/16727) proposes. With
it, cargo-schnee could emit one fetch derivation per repository from
`Cargo.lock` alone.

### Unit graph extraction

cargo-schnee uses the `cargo` crate as a Rust library. Cargo's internal build
pipeline has a planning phase that reads `Cargo.toml` and `Cargo.lock`,
resolves all dependencies, unifies feature flags, and filters by target
platform, producing a complete graph of every `rustc` invocation needed for
the build. cargo-schnee calls this planning phase via `ops::create_bcx()` and
stops before any actual compilation begins, extracting the unit graph for its
own use.

Cargo's unit graph is a `HashMap<Unit, Vec<UnitDep>>` where each `Unit`
represents a single `rustc` invocation and each `UnitDep` is a dependency
edge. cargo-schnee converts these into its own `NixUnit` type, which carries
the additional information needed to construct Nix derivations, such as store
paths, placeholder references, and build script outputs. The conversion is not
one-to-one: cargo may produce multiple `Unit` entries for the same crate with
different internal hash values representing different dependency resolution
variants. cargo-schnee deduplicates these by computing a *compilation
identity*, a deterministic string derived from `package_name`, `version`,
`target_name`, `mode`, `crate_types`, `edition`, `features`, and
`host_vs_target`, and merging all `Unit` variants sharing the same identity
into a single `NixUnit`. When merging dependencies, the lexicographically
smallest dep key per slot is chosen for determinism.

Each `NixUnit` is assigned a key such as `serde-1.0.228-serde-7922fbbd86da89dc`:
the package, version and target, a suffix for the unit kind, and the first
8 bytes of the SHA-256 of its compilation identity in hexadecimal. This key is
used to reference dependencies between units and to look up derivation store
paths during construction. It is stable across builds with the same
`Cargo.lock` and `Cargo.toml`.

Units exist in five kinds:

| Kind | Meaning |
|------|---------|
| `Compile` | Regular `rustc` invocation (lib, bin, proc-macro, cdylib, dylib) |
| `Doc` | Documentation generation via `rustdoc` |
| `TestCompile` | Compilation with `--test` flag (test/bench harness) |
| `BuildScriptCompile` | Compile a `build.rs` into a binary |
| `BuildScriptRun` | Execute the compiled `build.rs`, capturing its `cargo:` stdout |

Units are sorted topologically via Kahn's algorithm so that every
unit appears after all its dependencies. The queue uses a `BTreeSet` to
ensure deterministic ordering.

To illustrate, the [simple example](examples/simple/) has `serde` and
`serde_json` as dependencies. Running `cargo schnee graph` on it produces the
following graph with 24 units for 2 direct dependencies:

```mermaid
graph LR
    n0["itoa [lib]"]:::dep
    n1["memchr [lib]"]:::dep
    n2{{"build(proc-macro2) [compile]"}}:::build
    n3{{"build(proc-macro2) [run]"}}:::build
    n4{{"build(quote) [compile]"}}:::build
    n5{{"build(quote) [run]"}}:::build
    n6{{"build(serde) [compile]"}}:::build
    n7{{"build(serde) [run]"}}:::build
    n8{{"build(serde_core) [compile]"}}:::build
    n9{{"build(serde_core) [run]"}}:::build
    n10["serde_core [lib]"]:::dep
    n11{{"build(serde_json) [compile]"}}:::build
    n12{{"build(serde_json) [run]"}}:::build
    n13["unicode_ident [lib]"]:::dep
    n14["proc_macro2 [lib]"]:::dep
    n15["quote [lib]"]:::dep
    n16["syn [lib]"]:::dep
    n17[["serde_derive [proc-macro]"]]:::pmacro
    n18["serde [lib]"]:::dep
    n19{{"build(zmij) [compile]"}}:::build
    n20{{"build(zmij) [run]"}}:::build
    n21["zmij [lib]"]:::dep
    n22["serde_json [lib]"]:::dep
    n23(["test_project [bin]"]):::root

    n3 --> n2
    n5 --> n4
    n7 --> n6
    n9 --> n8
    n10 -.-> n9
    n12 --> n11
    n14 --> n13
    n14 -.-> n3
    n15 --> n14
    n15 -.-> n5
    n16 --> n14
    n16 --> n15
    n16 --> n13
    n17 --> n14
    n17 --> n15
    n17 --> n16
    n18 --> n10
    n18 --> n17
    n18 -.-> n7
    n20 --> n19
    n21 -.-> n20
    n22 --> n0
    n22 --> n1
    n22 --> n10
    n22 --> n21
    n22 -.-> n12
    n23 --> n18
    n23 --> n22

    classDef root fill:#f6d365,stroke:#f39c12,color:#000
    classDef local fill:#a8e6cf,stroke:#2ecc71,color:#000
    classDef dep fill:#74b9ff,stroke:#0984e3,color:#000
    classDef pmacro fill:#a29bfe,stroke:#6c5ce7,color:#000
    classDef build fill:#dfe6e9,stroke:#636e72,color:#000
```

| Shape | Meaning | Notes |
|-------|---------|-------|
| Rectangle (blue) | Library compilation | `rustc --crate-type lib` |
| Hexagon (grey) | [Build script](https://doc.rust-lang.org/cargo/reference/build-scripts.html) | **compile** produces the binary, **run** executes it and captures `cargo:` directives. Build scripts are pre-build steps that generate code, detect system libraries, or set compiler flags. |
| Subroutine (purple) | Proc-macro compilation | Loaded into the compiler at the dependent's compile time |
| Stadium (yellow) | Root binary | The final output copied to `target/debug/` |

Solid arrows are compile-time dependencies. Dashed arrows are build-script
dependencies; the library must wait for the build script to run before it
can compile.

### Derivation construction

Each `NixUnit` is converted into a Nix derivation JSON. All derivations are
[content-addressed](https://nixos.org/manual/nix/stable/language/advanced-attributes.html#adv-attr-__contentAddressed)
with `outputHashAlgo = "sha256"` and `outputHashMode = "nar"`, meaning the
output hash is not known ahead of time and is computed from the build result.
This is useful because two derivations that produce identical output will
share the same store path, even if they were built from different inputs.
Crate updates that don't change the compiled output are effectively free.

Since output paths are unknown until after
a derivation is built, references to dependency outputs use Nix's CA
placeholder scheme. A self-placeholder for the derivation's own output is
computed as `"/" + nix_base32(SHA-256("nix-output:" + outputName))`. To
reference another derivation's output, a downstream placeholder is computed as
`"/" + nix_base32(SHA-256("nix-upstream-output:" + hashPart + ":" +
outputPathName))`, where `hashPart` is the 32-character nix-base32 hash from
the dependency's `.drv` store path. Nix base32 uses the alphabet
`0123456789abcdfghijklmnpqrsvwxyz`.

#### Compile derivations

For `Compile` and `TestCompile` units, the derivation's builder script invokes
`rustc` directly with explicit flags:

```
rustc <source_file> \
  --sysroot <resolved_sysroot> \
  --crate-name <crate_name> \
  --edition <edition> \
  --crate-type <crate_type> \
  --emit dep-info,metadata,link \
  --extern <name>=<placeholder>/<filename> \
  -L dependency=<placeholder> \
  -C extra-filename=<hash> \
  -C metadata=<hash> \
  --cfg 'feature="<feature>"' \
  --error-format=json \
  --json=diagnostic-rendered-ansi
```

`--extern` tells `rustc` where to find a dependency's compiled artifact,
mapping its crate name to the `.rlib` or `.so` file produced by the
dependency's own derivation. The `-L` flags add search directories for
transitive dependencies not directly referenced by name.

The derivation sandbox has no `PATH`, so all tools like `mkdir` and `rustc`
are referenced by their full Nix store path. The script creates the output
directory, then invokes `rustc`.

Build scripts communicate with cargo by printing
[`cargo:` directives](https://doc.rust-lang.org/cargo/reference/build-scripts.html#outputs-of-the-build-script)
to stdout. These directives can set compiler flags via `cargo:rustc-cfg`,
inject environment variables via `cargo:rustc-env`, or tell the linker where
to find system libraries via `cargo:rustc-link-lib` and `cargo:rustc-link-search`.
If the unit depends on a build script, the compile derivation parses these
directives from the build script's output file and translates them into
additional `rustc` flags. For units that produce a linked artifact like
binaries, proc-macros, or cdylibs, link directives from all transitive build
script outputs are accumulated. `rustc`'s stderr is redirected to `$out/diagnostics`, then replayed to stderr
so that errors are visible both during the build and on cached rebuilds.

`inputDrvs` lists the derivations that must be built before the current: direct
dependencies, all transitive dependencies, build script compile and run
derivations, and `links` dependencies for `DEP_*` env var propagation.

`inputSrcs` lists store paths available in the sandbox. These are determined
by scanning the builder script for `/nix/store/` references and adding their
top-level store paths. The `rustc` closure is always included, which
transitively provides the sysroot and standard library. `coreutils` is added
for basic shell utilities. Units that need a linker or run build scripts also
get the `cc` closure. Build-script runs that can reach pkg-config also get
the closure of every package on `PKG_CONFIG_PATH`, see
[System libraries](#system-libraries). A linking unit gets no such closure:
it reaches a system library through the output of the build-script run that
named it, whose references Nix mounts.

#### Proc-macro specifics

[Proc-macro](https://doc.rust-lang.org/reference/procedural-macros.html)
crates are compiler plugins that generate code at compile time. Unlike
regular libraries, they are compiled into shared objects and loaded into the
compiler process when a dependent crate is built. This requires special
handling:

- `--extern proc_macro` without a path exposes the compiler's built-in
  `proc_macro` crate from the sysroot
- `-C prefer-dynamic` matches cargo's behavior for proc-macro compilation
- `--emit dep-info,link` omits `metadata` because proc-macros are loaded
  as shared objects by the compiler rather than linked as rlibs into the
  final binary
- The sysroot must include `librustc_driver` and `libLLVM`, provided by
  `rust-default` rather than `rust-std`

#### Build script derivations

Build scripts are split into two derivations, corresponding to the
`BuildScriptCompile` and `BuildScriptRun` unit kinds:

1. The **compile** derivation compiles `build.rs` into a binary, similar to a
   normal `Compile` derivation but targeting the host platform.

2. The **run** derivation executes the compiled binary with the standard cargo
   build-script environment variables: `OUT_DIR`, `CARGO_MANIFEST_DIR`,
   `TARGET`, `HOST`, `CARGO_CFG_*`, `CARGO_FEATURE_*`, `CARGO_PKG_*`, and
   others. The script's stdout is captured to `$out/output` for downstream
   derivations to parse. `PATH` includes `cc`, `coreutils`, the
   directories of `rustc` and `rustdoc`, which the script sees by their bare
   names as under Cargo, and the tools of `nativeBuildInputs`. A build
   script that can reach pkg-config also gets `pkg-config`, with
   `PKG_CONFIG_PATH` set from the host environment.

For crates with a `links` attribute, the corresponding environment variable
is set to tell the build script to use system libraries rather than vendoring
its own copy. For example, `openssl-sys`, which declares `links = "openssl"`, gets
`OPENSSL_NO_VENDOR=1`, and `libz-sys` gets `LIBZ_SYS_USE_PKG_CONFIG=1`.
These mappings come from a built-in table or
`[workspace.metadata.schnee.sys-env]` overrides in `Cargo.toml`:

```toml
[workspace.metadata.schnee.sys-env]
bzip2 = "BZIP2_SYS_USE_PKG_CONFIG"
lzma = "LZMA_SYS_USE_PKG_CONFIG"
```

For each dependency with a `links` attribute, the build script run derivation
reads that dependency's `$out/output` and exports
`DEP_<LINKS>_<KEY>=<value>` for all non-directive key-value pairs. This
implements cargo's
[links](https://doc.rust-lang.org/cargo/reference/build-scripts.html#the-links-manifest-key)
mechanism.

#### Job server

Under Cargo, every `rustc` shares one GNU make job server, so the codegen
threads of all concurrent compilations together stay at the core count. A Nix
builder has no job server, and each `rustc` then starts as many codegen
threads as it has codegen units. Derivations that run codegen therefore set
`__jobserver = "1"`. A Nix with the `jobserver` experimental feature gives such
a builder a job server that every opted-in build on the machine shares, and
`rustc` finds it in `CARGO_MAKEFLAGS`.

`Compile`, `TestCompile` and `BuildScriptCompile` derivations set the
attribute. `Check` and `Doc` derivations run no codegen and do not. A
`BuildScriptRun` derivation sets it when the build script depends on
`jobserver`, `cmake` or `autotools`, directly or transitively. `cc` with its
`parallel` feature reads the job server through `jobserver`, and `cmake` and
`autotools` pass `CARGO_MAKEFLAGS` on to `make` as `MAKEFLAGS`. The job server
uses the `fifo:` form, which needs GNU make 4.4 or later.

The attribute does not depend on the daemon, so a unit has the same derivation
path on every machine. A Nix without the feature exports it as the environment
variable `__jobserver` and otherwise ignores it.

#### Pipelined compilation

Cargo starts a library's dependents once rustc has written the library's
`.rmeta`, while its codegen still runs. A derivation's output exists only when
the build ends, so cargo-schnee gets the same overlap by splitting a library
into two derivations. The metadata half runs the library's rustc invocation
with `-Z no-codegen` and keeps only the `.rmeta`. The link half runs it
unchanged. Dependent libraries compile against the metadata half, and linking
units against the link halves.

A split repeats the frontend and adds a derivation, and it shortens the build
only where a library's codegen holds up the longest chain of units. So
cargo-schnee models the build on the current unit graph, with every unit
starting as soon as its inputs are done, and follows the modelled critical
path. It splits each library on the path whose dependent on the path is a
library and whose frontend took at most 60 % of its build, whatever its size,
and repeats this until the path holds no such library. It then undoes every
split whose removal lengthens the modelled build by less than 0.1 s. A
library off the path is therefore never split.

The model costs a unit at the CPU time Nix reports for its builder, because
that changes less with the host's load than wall time, but never above the
wall time, because parallel codegen spends several CPU seconds per second.
Without a CPU time the wall time stands in. It reads those times from a
pipeline profile, which a previous build records from Nix's
`--log-format internal-json` output with `log-profiling` enabled:

```sh
cargo schnee build --release --write-pipeline-profile pipeline.json
cargo schnee build --release --pipeline-profile pipeline.json
```

A split build runs more units at once than the build that recorded the
profile, and the contention can move the critical path onto a library the
profile left whole. So a profile is meant to be re-recorded from the builds it
plans, by giving both flags the same file:

```sh
cargo schnee build --release --pipeline-profile pipeline.json \
  --write-pipeline-profile pipeline.json
```

The recording then starts from the profile the build was planned with and
replaces the times of every unit that the build ran. Units that came from the
cache keep their earlier times, and metadata halves are not recorded, because
the link half records the library's frontend.

Without `--pipeline-profile` nothing is split and every derivation is as
before. With it, every rustc unit exports `RUSTC_BOOTSTRAP=1`, which
`-Z no-codegen` needs and which changes the crate hash. Both halves of a
library and every whole unit then share one crate hash, so a changed split
decision does not rebuild dependents. The profile is an ordinary file the user
keeps, and it holds times keyed by derivation name, so a stale profile changes
only which libraries are split.

### Derivation registration

Once the derivation JSON for each `NixUnit` has been constructed, it must be
written to the Nix store as a `.drv` file before Nix can build it. The
straightforward approach would be to spawn `nix derivation add` once per
derivation, but a typical build has hundreds of derivations and the subprocess
overhead adds up. Instead, cargo-schnee registers derivations from within its
own process by serializing, hashing, and talking to the Nix daemon directly.

Derivation JSON is serialized to
[ATerm](https://nixos.org/manual/nix/stable/protocols/derivation-aterm) format,
Nix's internal `.drv` file format, producing byte-identical output to `nix
derivation add`. Object keys are explicitly sorted at serialization time to
ensure determinism regardless of the underlying JSON map implementation.

The `.drv` store path is computed in-process using the same algorithm as Nix.
The ATerm bytes are hashed with SHA-256, then a fingerprint string is built
from the hash, the sorted references, and the store prefix. That fingerprint
is hashed again, XOR-folded from 32 bytes to 20, and encoded in nix-base32
to produce the final `/nix/store/<hash>-<name>.drv` path.

Because paths are computed client-side, construction never waits on the
daemon: derivations are constructed level-by-level in topological order
(in parallel within each level), each level's computed paths feeding the
next level's `inputDrvs`. A single batched `wopQueryValidPaths` round
trip then partitions the whole DAG into cache hits and misses — on a
warm store, registration is that one round trip. Misses are registered
via the Nix daemon Unix socket (resolved from `NIX_REMOTE`, then
`NIX_DAEMON_SOCKET_PATH`, then the system socket) using the
`wopAddTextToStore` operation, opcode 8, level-by-level so a drv's
references are always valid before its dependents are added. The daemon
protocol uses u64 little-endian integers and length-prefixed strings
padded to 8-byte boundaries; the socket is buffered so a message costs
one syscall, not one per protocol word. Tool closures (`rustc`, `cc`,
system libraries) are resolved over the same connection via
`wopQueryPathInfo` BFS instead of spawning `nix-store -qR` per root. If
the daemon connection fails, cargo-schnee falls back to the nix CLI for
both registration and closure queries.

When cargo-schnee itself runs inside a Nix derivation, as is the case with
`buildRustPackage` integration, the outer build must have
`requiredSystemFeatures = [ "recursive-nix" ]` so that the inner process can
access the Nix daemon socket from within the sandbox.

### Build and output copy

The root derivations are built via `nix-store --realise`. Nix resolves the
CA placeholder references in each `.drv`, substituting the actual output paths
once dependencies are built. Unchanged derivations are served from the Nix
store cache.

Output paths are copied from the Nix store to `target/debug/`, or
`target/<profile>/` for non-dev profiles and `target/<triple>/<profile>/` for
cross builds. Permissions are adjusted from the Nix store's read-only
`0444`/`0555` to writable `0644`/`0755`.

## Usage

The recommended way to use cargo-schnee is through a cargo wrapper that
transparently redirects `cargo build`, `cargo check`, `cargo run`, `cargo test`,
`cargo bench`, and `cargo doc` to their `cargo schnee` equivalents. The wrapper
also forwards `-p`/`--package`, `--features`, `--no-default-features`, Cargo's target
selection flags such as `--bin`, `--lib` and `--all-targets`,
`--manifest-path`, `--target`, and `--profile`. For `cargo doc`, the wrapper
additionally forwards `--no-deps` and `--document-private-items`. The
[simple example](examples/simple/) demonstrates this approach with a
`devShell` and both packaging methods described below. For development shells, create the wrapper via
`makeCargoWrapper`:

```nix
let
  schneeToolchain = cargo-schnee.lib.makeCargoWrapper {
    inherit pkgs rustToolchain;
    cargo = lib.getExe' rustToolchain "cargo";
    overrides = cargo-schnee.lib.cargoOverrides { inherit pkgs; };
  };
in {
  devShells.default = pkgs.mkShell {
    buildInputs = [ schneeToolchain pkgs.nix pkgs.pkg-config ];
  };
}
```

```sh
# With the wrapper, regular cargo commands use cargo-schnee automatically.
cargo build
cargo check
cargo doc
cargo build --release
cargo build --profile bench

# Or invoke cargo-schnee directly.
cargo schnee build --manifest-path path/to/Cargo.toml
cargo schnee check --manifest-path path/to/Cargo.toml
cargo schnee doc --manifest-path path/to/Cargo.toml --no-deps
cargo schnee run --manifest-path path/to/Cargo.toml -- --arg1 value
cargo schnee test --manifest-path path/to/Cargo.toml -- --test-threads=1
cargo schnee bench --manifest-path path/to/Cargo.toml

# Pass -vv for Nix build logs.
cargo schnee build -vv --manifest-path examples/simple/Cargo.toml

# Build a specific package in a workspace.
cargo build -p my-crate

# Build with specific features.
cargo build --features serde,json --no-default-features

# Generate docs for workspace crates only, including private items.
cargo doc --no-deps --document-private-items
```

The `--vendor-dir` flag is available on all subcommands for providing a pre-vendored directory
already in the Nix store.

### Cross-compilation

The [cross example](examples/cross/) demonstrates cross-compiling to
`aarch64-unknown-linux-gnu`. The key difference from a native build is using
`pkgsCross` to get a `makeRustPlatform` whose `stdenv.hostPlatform` is the
target architecture, and adding the cross-linker to the toolchain:

```nix
let
  crossPkgs = pkgs.pkgsCross.aarch64-multiplatform;

  rustToolchain = pkgs.rust-bin.stable.latest.default.override {
    targets = [ "aarch64-unknown-linux-gnu" ];
  };

  schneeToolchain = cargo-schnee.lib.makeCargoWrapper {
    inherit pkgs rustToolchain;
    cargo = lib.getExe' rustToolchain "cargo";
    overrides = cargo-schnee.lib.cargoOverrides { inherit pkgs; };
  };

  crossRustPlatform = crossPkgs.makeRustPlatform {
    cargo = schneeToolchain;
    rustc = schneeToolchain;
  };
in {
  packages.default = crossRustPlatform.buildRustPackage {
    pname = "my-project";
    version = "0.1.0";
    src = ./.;
    cargoLock.lockFile = ./Cargo.lock;
    nativeBuildInputs = [ pkgs.nix ];
    requiredSystemFeatures = [ "recursive-nix" ];
    NIX_CONFIG = "extra-experimental-features = flakes pipe-operators ca-derivations";
    auditable = false;
    doCheck = false;
  };
}
```

### Windows cross-compilation

The [cross-windows example](examples/cross-windows/) demonstrates
cross-compiling to `x86_64-pc-windows-msvc`. MSVC targets require the Windows
SDK, an LLVM-based linker such as `lld-link`, and a way to run the resulting
binaries such as Wine. Your nixpkgs config must include
`microsoftVisualStudioLicenseAccepted = true` to fetch the SDK.

The `XWIN_DIR` environment variable must point to the Windows SDK store path,
typically `pkgs.windows.sdk`. cargo-schnee reads it to locate the CRT and
SDK libraries needed for linking. For build scripts that use the `cc` crate,
`CARGO_SCHNEE_PASSTHRU_ENVS` forwards host-side toolchain variables like
`CC` and `AR` into build-script derivations. For running cross-compiled
binaries with `cargo schnee run`, `test`, or `bench`,
`CARGO_TARGET_<TRIPLE>_RUNNER` specifies the runner.

A development shell for Windows cross-compilation:

```nix
let
  pkgs = import nixpkgs {
    inherit system;
    overlays = [ (import rust-overlay) ];
    config = {
      allowUnfree = true;
      microsoftVisualStudioLicenseAccepted = true;
    };
  };

  rustToolchain = pkgs.rust-bin.stable.latest.default.override {
    targets = [ "x86_64-pc-windows-msvc" ];
  };

  schneeToolchain = cargo-schnee.lib.makeCargoWrapper {
    inherit pkgs rustToolchain;
    cargo = lib.getExe' rustToolchain "cargo";
    overrides = cargo-schnee.lib.cargoOverrides { inherit pkgs; };
  };
in {
  devShells.default = pkgs.mkShell {
    buildInputs = [
      schneeToolchain
      pkgs.llvmPackages.bintools-unwrapped
      pkgs.llvmPackages.clang-unwrapped
      pkgs.wineWow64Packages.stable
      pkgs.nix
    ];

    XWIN_DIR = "${pkgs.windows.sdk}";
    CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_LINKER = "lld-link";
    CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUNNER = "wine";

    CARGO_SCHNEE_PASSTHRU_ENVS = "CC_x86_64_pc_windows_msvc AR_x86_64_pc_windows_msvc";
    CC_x86_64_pc_windows_msvc = "clang-cl";
    AR_x86_64_pc_windows_msvc = "llvm-lib";
  };
}
```

See [`examples/cross-windows/`](examples/cross-windows/) for the full
`devShell` and `buildRustPackage` setup, and
[`examples/build-package-cross-windows/`](examples/build-package-cross-windows/)
for the `lib.buildPackage` equivalent.

### System libraries

A build script sees the host's `PKG_CONFIG_PATH` and `PKG_CONFIG_PATH_FOR_TARGET`,
the closure of every package they name and `pkg-config` on `PATH` only when it
can reach pkg-config: its package declares `links`, or its build dependencies
include `pkg-config`, `system-deps`, `metadeps`, `cmake` or `autotools`. Every
other derivation is independent of those variables, so a development shell and
a `lib.buildPackage` build that differ only in them share every unit outside
these build scripts.

A build script that runs `pkg-config` by itself, without any of these
dependencies or a `links` key, fails with `pkg-config: not found`. Name its
package in the workspace manifest:

```toml
[workspace.metadata.schnee]
pkg-config-packages = ["my-sys"]
```

### Custom `-sys` crate environment variables

cargo-schnee has a built-in table that tells common `-sys` crates to use
`pkg-config`, such as `LIBGIT2_NO_VENDOR=1` and `OPENSSL_NO_VENDOR=1`. For `-sys`
crates not in the table, add a `[workspace.metadata.schnee.sys-env]` or
`[package.metadata.schnee.sys-env]` section to your `Cargo.toml`:

```toml
[workspace.metadata.schnee.sys-env]
# links name = "ENV_VAR_TO_SET".
bzip2 = "BZIP2_SYS_USE_PKG_CONFIG"
lzma = "LZMA_SYS_USE_PKG_CONFIG"
```

The key is the crate's
[`links`](https://doc.rust-lang.org/cargo/reference/build-scripts.html#the-links-manifest-key)
value as declared in its `Cargo.toml`, and the value is the environment variable to set
to `1` during the build script run.

### Including generated files

By default, cargo-schnee only includes files tracked by git in the Nix store
source tree. If your build produces generated source files that are gitignored
but needed for compilation, for example from code generators or proto compilation,
list them with glob patterns in `[workspace.metadata.schnee]` or
`[package.metadata.schnee]`:

```toml
[workspace.metadata.schnee]
extra-includes = ["src/generated/**/*.rs", "proto/out/*.rs"]
```

Files matching these patterns are added to the source tree even if they appear
in `.gitignore`. Files outside the project directory are supported and are
stored with a `.parent` prefix in the Nix store tree.

### Files outside a package

Each unit of a local package sees only its package's own directory, so an edit
in one package leaves every other package's derivations alone. The directory
sits at its place in the workspace, so a member at `crates/foo` sees a
`CARGO_MANIFEST_DIR` ending in `crates/foo`, as under Cargo. A package at the
workspace root sees the root without the member directories. A package whose
build script or code reads files outside its package directory, for example a
shared `../spec/` tree read by a build script, an `include_str!` or a proc
macro such as `rust-embed`, must name them in its `Cargo.toml`, relative to
the package:

```toml
[package.metadata.schnee]
extra-includes = ["../spec/**"]
```

Every unit of that package sees those files, at their usual place relative to
its directory, so an edit to one of them rebuilds that package alone. The
patterns of `[workspace.metadata.schnee] extra-includes` that no package
directory holds reach every local unit. When a build script names a missing
path in `cargo:rerun-if-changed`, cargo-schnee prints the path and points at
this key.

### Runtime references

Nix treats every store path whose hash appears in an output as a runtime
dependency of it. A unit's build-time inputs therefore never appear in its
output under their store paths. rustc and rustdoc get `--remap-path-prefix`
and C and C++ compilers run by build scripts get `-ffile-prefix-map` for every
input they may name, so a source file, an `OUT_DIR` file read through
`include!` or a C header appears as `/schnee/<name>/...` in panic messages and
debug info. For a Windows target, lld-link records each library it read in the
PDB, and clang-cl records each object's own path in its CodeView data. Neither
offers a remapping, so the hashes in PDB, rlib and `.lib` files are overwritten
with `e`.

`--remap-path-prefix` does not reach a value that `env!` puts into the
output. A store path in a build script's `cargo::rustc-env` value therefore
reaches rustc as `/proc/self/fd/<n>/...`, on a descriptor the unit opens on
that store path. The value holds no store hash, so a doc URL built from
`CARGO_MANIFEST_DIR` is no runtime reference, and rustc and proc macros still
resolve it, so `include!(env!("..."))` reads the file it names. A test binary
sees the store path itself when it runs.

Each unit whose code reaches a root declares what its output may refer to. A
library may refer to nothing, which Nix checks through `allowedReferences`. A
linked binary may refer to the store paths its dynamic loader reads, that is
the interpreter and the run path of each ELF file, so a Windows binary may
refer to nothing. The linker writes those paths, so `schnee-refs` checks this
contract inside the build instead of Nix. A unit with any other
reference fails and names the file and the bytes around the path:

```
cargo-schnee: app-1f0c2e5d9a3b4c71 refers to /nix/store/2m61q77i5frsajxw3k8w13q23hl4r5dn-app in 1 place, which is not a runtime reference of this unit:
    at byte 34283: /nix/store/2m61q77i5frsajxw3k8w13q23hl4r5dn-app
```

No remapping hides a path compiled in through `env!("CARGO_MANIFEST_DIR")` or
another environment variable, so such a value has to come from somewhere else
at run time. A binary that loads a library at run time names it in its
package's `Cargo.toml`, by store path or by name:

```toml
[package.metadata.schnee]
runtime-references = ["tesseract"]
```

`lib.buildPackage` holds the installed output of a Windows target to
`runtimeReferences`, which is empty unless `postInstall` adds a store path.

### Sharing a resolution across packages

Cargo unifies features across whatever a single command line names, so
`-p a` and `-p b` resolve two different graphs even for the crates they
share. Packaging each binary of a workspace separately therefore
recompiles the common dependencies once per binary, with different
feature sets and different unit derivations.

Declare a resolution scope to pin the resolution input independently of
the request. The table lives in the workspace manifest only — a member
declaring its own scope would reintroduce the divergence — and is keyed
by target triple with a `default` fallback:

```toml
[workspace.metadata.schnee.resolution]
default = "workspace"
x86_64-pc-windows-msvc = { packages = ["app", "installer", "updater"] }
```

A value is either the string `"workspace"`, meaning every member, or a
table with `packages` and an optional `exclude`. Name the scope from
`lib.buildPackage` and from `lib.unitGraph`:

```nix
self.lib.buildPackage {
  inherit pkgs src cargoDeps;
  package = "installer";
  target = "x86_64-pc-windows-msvc";
  resolutionScope = "x86_64-pc-windows-msvc";
}
```

Cargo then resolves over the scope, and `package` becomes a
post-resolution root filter: the plan is pruned to what the requested
roots reach, and every sibling naming the same scope gets byte-identical
derivations for the units they share. Asking for a package outside the
scope is a hard error naming the manifest key.

`lib.unitGraph` takes the same `resolutionScope`, so one pre-computed
graph serves every package in the scope. Pass `allTargets = true` when
the graph also has to serve a `--all-targets` clippy gate — that unit
set is larger, and the cache key records the difference.

### Packaging with `lib.buildPackage`

For straightforward packaging, `lib.buildPackage` handles all the toolchain
wiring, `buildRustPackage` invariants, and install phase automatically.

```nix
cargo-schnee.lib.buildPackage {
  inherit pkgs src;
  cargoLock = ./Cargo.lock;
}
```

For workspaces with multiple packages, specify which one to build with the
`package` attribute. The `pname` and `version` are read from the member's
`Cargo.toml` automatically.

```nix
cargo-schnee.lib.buildPackage {
  inherit pkgs src;
  cargoLock = src + "/Cargo.lock";
  package = "greeter";
}
```

For cross-compilation, pass the `target` triple and put the cross linker in
`nativeBuildInputs`, where the planner finds `<triple>-gcc` on `PATH`. The
`rustToolchain` must include the cross target.

```nix
cargo-schnee.lib.buildPackage {
  inherit pkgs src rustToolchain;
  target = "aarch64-unknown-linux-gnu";
  cargoLock = ./Cargo.lock;
  nativeBuildInputs = [ pkgs.pkgsCross.aarch64-multiplatform.stdenv.cc ];
}
```

Instead of `cargoLock`, you can pass `cargoDeps` as a pre-fetched dependency
store path.

Builds that share a lockfile should vendor it once with `lib.vendorCargoLock`
and pass the result as `cargoDeps`. Nix does not memoise function calls, so
each build given `cargoLock` instantiates a fetch derivation for every crate
again.

```nix
let
  cargoDeps = cargo-schnee.lib.vendorCargoLock {
    inherit pkgs;
    lockFile = ./Cargo.lock;
  };
in
cargo-schnee.lib.buildPackage { inherit pkgs src cargoDeps; }
```

The vendor directory's `.cargo/config.toml` points every source at the
directory by its absolute path, so another tool that runs cargo over the
vendored sources, such as `cargo metadata`, `cargo about` or `cargo deny`, can
use it in place or copied to `$CARGO_HOME`.

Other supported attributes include `rustToolchain`, `target`, `buildInputs`,
`nativeBuildInputs`, `cargoExtraArgs`, `env`, `passthruEnv`, `extraSources`,
`unitSetup`, `buildType`, `features`, `noDefaultFeatures`, `preBuild`,
`postInstall`, `postFixup`, `dontStrip`, `separateDebugInfo`, and `meta`.
`cargoHash`, `hostPkgs`, `doCheck`, `preCheck`, `postCheck`, `postBuild`,
`dontBuild` and `installPhase` are rejected with an error. Tests run through
`lib.testPackage` instead of `doCheck`.

The installed output goes through stdenv's fixup, as any stdenv package does.
It strips the binaries' debug info unless `dontStrip` is set, and
`separateDebugInfo` keeps that debug info in a `debug` output instead.

`lib.testPackage` runs each test binary as `cargo test` does: in its
package's directory, inside a writable copy of `src`, with the variables
Cargo sets for a test process. Those are `CARGO_MANIFEST_DIR`,
`CARGO_MANIFEST_PATH`, `CARGO_PKG_*`, `OUT_DIR`, `CARGO_BIN_EXE_*`, `CARGO`,
the build script's `cargo::rustc-env` values and the `[env]` table of
`.cargo/config.toml`. `CARGO_TARGET_TMPDIR` names a writable directory
shared by the run's test binaries.

#### `buildInputs`

`buildInputs` reaches the per-crate derivations in two ways, together with
everything each input propagates, as stdenv gathers it. A build script that
can run pkg-config sees `PKG_CONFIG_PATH` over the `lib/pkgconfig` and
`share/pkgconfig` directories of those packages.
A unit that links a binary, test or shared library for the target searches
the `lib` directory of every input through `-L native=`, so a crate that names
its library only through `#[link(name = "…")]`, with no build script, still
links. In a devshell, set `LIBRARY_PATH` to the same directories.

`nativeBuildInputs` reaches every build-script run, together with what it
propagates. The `bin` directory of each package is on the script's `PATH`,
so a build script that runs `protoc` or `cmake` finds it as under Cargo.
A unit that links takes none of these tools by default, so a package added
to `nativeBuildInputs` leaves its derivation alone. It takes what its link
names:

- The tool that a `-fuse-ld=<name>` link argument in its rustflags names.
  GCC and Clang look that up as `ld.<name>`, which the planner resolves on
  its own `PATH`, so the package that holds it belongs in
  `nativeBuildInputs`. A name the planner does not find is left to the C
  compiler, which ships `ld.bfd` itself.
- The packages of `linkerInputs`, for a tool that no flag names, such as one
  a linker wrapper script runs. Their `bin` directories are on the `PATH` of
  every unit that links.

A linker that `[target.<triple>]` of `.cargo/config.toml` or
`CARGO_TARGET_<TRIPLE>_LINKER` sets for the build machine's triple links
every unit built for that triple, as under Cargo. The planner resolves a
bare name such as `clang` on its own `PATH`, so the package that holds the
linker belongs in `nativeBuildInputs`. A `target.'cfg(…)'.linker` entry is
not read.

#### `env`

`env` is an attribute set of environment variables injected into the
`buildRustPackage` derivation. These variables are available during all build
phases but do not propagate into individual per-crate build-script
derivations created by cargo-schnee.

```nix
cargo-schnee.lib.buildPackage {
  inherit pkgs src;
  cargoLock = ./Cargo.lock;
  env = {
    XWIN_DIR = "${pkgs.windows.sdk}";
    CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_LINKER = "lld-link";
  };
}
```

#### `passthruEnv`

`passthruEnv` is a list of environment variable names whose values are
forwarded from the outer derivation environment into every build-script
derivation in the dependency graph, including transitive vendored
dependencies. Build scripts run in isolated Nix derivations that do not
inherit the parent derivation's environment, so this is the mechanism for
making host-side variables like `LIBCLANG_PATH` available to them.

```nix
cargo-schnee.lib.buildPackage {
  inherit pkgs src;
  cargoLock = ./Cargo.lock;
  passthruEnv = [ "LIBCLANG_PATH" "BINDGEN_EXTRA_CLANG_ARGS" ];
  env = {
    LIBCLANG_PATH = "${pkgs.llvmPackages.libclang.lib}/lib";
    BINDGEN_EXTRA_CLANG_ARGS = "-isystem ${pkgs.glibc.dev}/include";
  };
}
```

Variables listed in `passthruEnv` must also have values set via `env` so
that they are present in the derivation environment where cargo-schnee runs.
If a name is listed but the corresponding variable is not set, cargo-schnee
emits a warning and skips it.

In devshell workflows, set `CARGO_SCHNEE_PASSTHRU_ENVS` as a space-separated
list of variable names to forward.

```nix
devShells.default = pkgs.mkShell {
  CARGO_SCHNEE_PASSTHRU_ENVS = "LIBCLANG_PATH BINDGEN_EXTRA_CLANG_ARGS";
  LIBCLANG_PATH = "${pkgs.llvmPackages.libclang.lib}/lib";
  BINDGEN_EXTRA_CLANG_ARGS = "-isystem ${pkgs.glibc.dev}/include";
};
```

#### `unitSetup`

`unitSetup` is an ordered list of rules that source caller-supplied shell
scripts inside selected per-unit sandboxes, immediately before the compiler,
rustdoc, clippy-driver, or build-script invocation runs. Use it when a
compilation depends on external state at execution time — the driving case is
sqlx's `query!` macro family, which expands against a live `DATABASE_URL` and
writes query metadata into `SQLX_OFFLINE_DIR` as a side effect of compilation.

```nix
cargo-schnee.lib.buildPackage {
  inherit pkgs src;
  cargoLock = ./Cargo.lock;
  unitSetup = [
    {
      # Cargo package name, or "*" to match every package. Matches
      # vendored dependencies as well as workspace members.
      package = "my-backend";
      # Unit kinds the rule applies to. Default: the four macro-expansion
      # kinds — compile, check, test-compile, doc. The build-script kinds
      # build-script-compile and build-script-run may be named explicitly.
      kinds = [ "check" ];
      # Optional filter on cargo target names, e.g. restrict to the lib
      # target of a package that also has bins. Default: all targets.
      targets = [ "my-backend" ];
      # Store path of a shell script.
      script = ./setup.sh;
    }
  ];
}
```

Every rule matching a unit contributes its script, sourced in list order.
The script contract:

- The script is *sourced*, not executed: its exports persist into the
  subsequent compiler or build-script invocation, and an `EXIT` trap it sets
  fires when the surrounding script exits — after the work completes — giving
  daemonised helpers (e.g. an embedded PostgreSQL on a Unix socket) a defined
  shutdown point.
- It runs after all cargo environment exports, so `CARGO_MANIFEST_DIR`,
  `CARGO_PKG_NAME`, and friends are readable, and `$out` already exists.
- `SCHNEE_AUX_DIR` is exported, naming a directory the script may create and
  populate with auxiliary output. The install step merges each *root* unit's
  aux directory into `$out/schnee-aux/<target-name>/` in the package output.
  Only root units surface this way: aux output written in a non-root unit
  (e.g. a dependency's compile unit) stays inside that unit's own store
  output and is not installed. Doc roots have no target name; the install
  step warns when it discards their aux output for that reason.
- A nonzero exit fails the unit with that exit code; stderr passes through.
- The script runs mid-chain in the unit's build shell: it must not `cd` or
  change shell options (`set -e`, `set -u`, …), which would perturb the
  driver invocation that follows it.
- The sandbox has no network and no default `PATH`; scripts must reference
  tools by absolute store path. The script and its reference closure are
  mounted automatically.

With `unitSetup` absent or empty, every generated derivation is byte-identical
to a run without the feature; with rules present, only matching units change
and all other units keep sharing caches with ordinary builds. A rule matching
a vendored package forks that package's unit caches — the intended meaning,
not an error. `lib.testPackage` and `lib.clippyPackage` forward `unitSetup`
like any shared argument; clippy units are check units with a swapped driver,
so `kinds = [ "check" ]` covers them.

Matching limitations: `package` compares by name only, so when the dependency
graph carries a crate at several versions a rule matches all of them; and
`targets` compares names with `-` collapsed to `_`, so it cannot distinguish a
lib target from a same-named bin target. The planner warns about any rule that
matched no unit in the plan — usually a typo'd package or target name, though
a rule list shared between build, test, and clippy packages can legitimately
match nothing in one of them.

##### Scoping

A rule's `script` is mounted in the planner sandbox together with its whole
reference closure, so every rule a call carries is a build input of that
call. A script naming an expensive derivation — a generated query cache, a
fixture corpus — would therefore block every package sharing the rule list on
building it, including packages whose plan never contains the crate the rule
names.

Rules are scoped to the call before they reach the planner. When `package`
names a workspace member, the plan covers that member and the crates
reachable from it over path dependencies, so a rule naming a member outside
that set is dropped and its closure is not built. Declaring the whole rule
list once, in arguments shared across a workspace, is therefore the intended
usage: each call takes the rules that concern it.

The filter never drops a rule the plan could match. Rules with `package =
"*"`, rules naming something that is not a workspace member — a vendored
dependency, a path dependency in a sibling workspace — and every rule on a
call with no `package` argument are all kept, because their reachability is
not decidable from the workspace manifests. A call whose path dependencies
leave this workspace keeps every rule for the same reason. Rules are
validated before scoping, so a malformed rule still fails the call that
declares it even when it is dropped.

`lib.testPackage` additionally accepts `testRunnerSetup`, a single script
store path sourced in the test runner before the first test binary executes,
under the same contract (`SCHNEE_AUX_DIR` is `$out/schnee-aux` in the runner's
output; the `EXIT` trap runs after the last binary exits).

For Windows targets, `buildPackage` automatically sets `dontFixup = true`
because patchelf and strip do not work on PE binaries. When `doCheck` is
enabled for a Windows target, Wine is configured as the test runner
automatically.

See [`examples/build-package/`](examples/build-package/)
for a workspace example,
[`examples/build-package-cross/`](examples/build-package-cross/) for
cross-compilation, and
[`examples/build-package-cross-windows/`](examples/build-package-cross-windows/)
for Windows cross-compilation.

### Documentation with `lib.buildDoc`

`lib.buildDoc` generates rustdoc HTML documentation via cargo-schnee. It
shares the same source setup as `buildPackage`, including vendoring, toolchain
wrapping, `extraSources`, and `passthruEnv`, but runs `cargo doc` instead of
`cargo build` and installs the HTML output to `$out/share/doc`.

```nix
cargo-schnee.lib.buildDoc {
  inherit pkgs src;
  cargoLock = ./Cargo.lock;
}
```

Doc-specific options:

| Attribute | Default | Description |
|-----------|---------|-------------|
| `noDeps` | `true` | Only document workspace crates, not dependencies. |
| `documentPrivateItems` | `false` | Include private items in generated documentation. |

For workspaces with build scripts that reference files outside the project
tree via `extra-includes`, pass the same `extraSources` as the build
derivation so that build scripts can resolve those paths.

```nix
cargo-schnee.lib.buildDoc {
  inherit pkgs src;
  cargoLock = ./Cargo.lock;
  extraSources = {
    "../spec" = ../spec;
  };
}
```

All other `buildPackage` attributes are supported: `package`, `rustToolchain`,
`nativeBuildInputs`, `buildInputs`, `cargoExtraArgs`, `env`, `passthruEnv`,
`preBuild`, `postBuild`, `postInstall`, and `meta`.

See [`examples/build-package/nix/packages/doc.nix`](examples/build-package/nix/packages/doc.nix)
for a workspace example.

### Packaging with `buildRustPackage`

For cases that need more control over the build, you can wire
`makeCargoWrapper` and `buildRustPackage` manually. The wrapper intercepts
`cargo build` and redirects it to `cargo schnee build`, while forwarding all
other subcommands to the real `cargo`.

```nix
{
  inputs = {
    cargo-schnee.url = "github:poly2it/cargo-schnee";
    nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs = { self, nixpkgs, rust-overlay, cargo-schnee }:
    let
      systems = [ "x86_64-linux" "aarch64-linux" "x86_64-darwin" "aarch64-darwin" ];
      forAllSystems = f: nixpkgs.lib.genAttrs systems f;

      mkSystem = system:
        let
          pkgs = import nixpkgs {
            inherit system;
            overlays = [ (import rust-overlay) ];
          };
          inherit (pkgs) lib;
          rustToolchain = pkgs.rust-bin.stable.latest.default;

          schneeToolchain = cargo-schnee.lib.makeCargoWrapper {
            inherit pkgs rustToolchain;
            cargo = lib.getExe' rustToolchain "cargo";
            overrides = cargo-schnee.lib.cargoOverrides { inherit pkgs; };
          };

          rustPlatform = pkgs.makeRustPlatform {
            cargo = schneeToolchain;
            rustc = schneeToolchain;
          };
        in {
          packages.default = rustPlatform.buildRustPackage {
            pname = "my-project";
            version = "0.1.0";
            src = ./.;
            cargoLock.lockFile = ./Cargo.lock;
            nativeBuildInputs = [ pkgs.nix ];
            requiredSystemFeatures = [ "recursive-nix" ];
            NIX_CONFIG = "extra-experimental-features = flakes pipe-operators ca-derivations";
            auditable = false;
            doCheck = false;
          };
        };
    in {
      packages = forAllSystems (system: (mkSystem system).packages);
    };
}
```

Key points:

- `requiredSystemFeatures = [ "recursive-nix" ]` gives cargo-schnee access to
  the Nix daemon from within the sandbox.
- `NIX_CONFIG` enables CA derivations inside the build.
- `auditable = false` prevents `cargo-auditable` from wrapping cargo, which
  would bypass the schnee wrapper.

See [`examples/simple/flake.nix`](examples/simple/flake.nix) for a complete
working example.

### Debugging and profiling

```sh
# Dump the Nix derivation graph as a Mermaid flowchart to stdout.
cargo schnee graph --manifest-path examples/simple/Cargo.toml

# Dump the cargo-level unit graph as JSON to stdout.
cargo schnee plan --manifest-path examples/simple/Cargo.toml

# Write a per-derivation timing report to a file.
cargo schnee build --write-profile-to profile.txt \
    --manifest-path examples/simple/Cargo.toml

# Verify in-process .drv path computation against nix derivation add.
cargo schnee build --verify-drv-paths \
    --manifest-path examples/simple/Cargo.toml
```

### Pre-computed unit graphs

The planner's cargo bootstrap (resolve + unit extraction) is the
largest phase of a warm replan. `lib.unitGraph` moves it into its own
derivation containing the workspace's unit graph. The graph takes `src`
as an input, so any source edit rebuilds it; the reuse it buys is
across consumers of one source, not across edits to it.

`lib.buildPackage` wires this automatically whenever the
resolver-relevant selection is fully expressed in structured args
(`package`, `features`, `noDefaultFeatures`, `buildType`, `target`,
`intent`); any `cargoExtraArgs` entry disables it, since those flags
could affect resolution invisibly. Pass `autoUnitGraph = false` to opt
out, or wire a graph manually through the buildPackage `env`:

```nix
let
  graph = self.lib.unitGraph {
    inherit pkgs rustToolchain;
    src = ./.;
    cargoDeps = cargoVendoredDeps;
  };
in
self.lib.buildPackage {
  inherit pkgs rustToolchain;
  src = ./.;
  cargoDeps = cargoVendoredDeps;
  env = { CARGO_SCHNEE_UNIT_GRAPH = "${graph}"; };
}
```

The graph is keyed on cargo's resolution inputs (Cargo.lock + every
workspace Cargo.toml + the vendor dir + cargo-schnee version + profile
+ target + features), so it's shared across worktrees, branches, and
machines with the same lockfile. cargo-schnee validates the embedded
key on load and falls through to a fresh bootstrap on any mismatch, so
a stale or wrong-input graph is silently ignored rather than served.

### Environment variables

| Variable | Description |
|----------|-------------|
| `XWIN_DIR` | Path to the Windows SDK store path, typically `pkgs.windows.sdk`. Required for MSVC targets. |
| `CARGO_SCHNEE_PASSTHRU_ENVS` | Space-separated list of environment variable names to forward into build-script derivations. |
| `CARGO_TARGET_<TRIPLE>_LINKER` | Cross-linker for the given target triple. Used in derivation builder scripts. |
| `CARGO_TARGET_<TRIPLE>_RUNNER` | Runner for cross-compiled binaries, such as `wine`. Required by `run`, `test`, and `bench` on cross targets. |
| `CARGO_SCHNEE_UNIT_GRAPH` | Path (file or directory containing `graph.json`) to a pre-computed unit-graph entry from `cargo-schnee compute-graph` or `lib.unitGraph`. cargo-schnee validates the embedded key against the current invocation's resolution inputs and falls back to a fresh bootstrap on mismatch. |
| `CARGO_SCHNEE_TRACE` | Path to write a `chrome://tracing` JSON file capturing the planner's internal phases (`extract_units`, `query_closures`, `compute_topo_levels`, `register_derivations`). Disabled when unset. |
| `SCHNEE_LOG` | Tracing-subscriber filter, same syntax as `RUST_LOG`. Defaults to `cargo_schnee=warn` (verbosity bumps with `-v`/`-vv`/`-vvv`). |
