"""Compare the environments in upstream Cargo's dumps with cargo-schnee's.

Each argument pair names a dump from upstream Cargo and one from
cargo-schnee. A dump holds `### <unit>` sections of `NAME=value` lines. The
comparison fails when a unit is missing from one dump, or a name is set for
a unit under one and not the other, unless a list below allows it.
"""
import sys

# Set by upstream Cargo alone.
CARGO_ONLY = {
    # Cargo's dynamic library search path. cargo-schnee's units find their
    # libraries through the run paths the linker and `autoPatchelfHook` set.
    "LD_LIBRARY_PATH",
    # The harness sets it for Cargo, which passes its environment on.
    "ENV_PARITY_OUT",
}
CARGO_ONLY_IN_BUILD_SCRIPTS = {
    # A build-script run joins the job server only when its dependencies
    # show it spawns work that takes tokens.
    "CARGO_MAKEFLAGS",
}

# Set by the Nix builder or by cargo-schnee's own scripts.
SANDBOX = {
    "NIX_BUILD_CORES", "NIX_BUILD_TOP", "NIX_LOG_FD", "NIX_STORE",
    "NIX_JOBSERVER_AUTH", "__jobserver", "TEMP", "TEMPDIR", "TMP", "TMPDIR",
    "TERM", "OLDPWD", "_", "out", "preferLocalBuild", "allowedReferences",
    "schneeRuntimeReferences",
    # Path remaps for C compilers, and the shim that keeps copied files
    # writable, in a build-script run.
    "CFLAGS", "CXXFLAGS", "LD_PRELOAD",
}

# The test runner is a nixpkgs `runCommand`, whose own variables reach the
# test, so at run time only names Cargo could have set are compared.
RUNTIME_SECTIONS = {"app-test-runtime"}


def cargo_like(name):
    return name.startswith(("CARGO", "RUST")) or name == "OUT_DIR"


def sections(path):
    out, cur = {}, None
    with open(path) as f:
        for line in f.read().splitlines():
            if line.startswith("### "):
                cur = out.setdefault(line[4:].strip(), set())
            elif cur is not None and "=" in line:
                cur.add(line.partition("=")[0])
    return out


def problems(unit, cargo, schnee):
    allowed = CARGO_ONLY | (CARGO_ONLY_IN_BUILD_SCRIPTS if unit.endswith("-build-script") else set())
    missing = sorted(cargo - schnee - allowed)
    extra = schnee - cargo
    if unit in RUNTIME_SECTIONS:
        extra = {n for n in extra if cargo_like(n)}
    else:
        extra -= SANDBOX
    out = []
    if missing:
        out.append(f"{unit}: cargo-schnee does not set {', '.join(missing)}")
    if extra:
        out.append(f"{unit}: upstream Cargo does not set {', '.join(sorted(extra))}")
    return out


def main(args):
    found = []
    for cargo_path, schnee_path in zip(args[0::2], args[1::2]):
        cargo, schnee = sections(cargo_path), sections(schnee_path)
        for unit in sorted(set(cargo) ^ set(schnee)):
            found.append(f"{unit}: only one side has this unit")
        for unit in sorted(set(cargo) & set(schnee)):
            found.extend(problems(unit, cargo[unit], schnee[unit]))
    for line in found:
        print(line)
    sys.exit(1 if found else 0)


main(sys.argv[1:])
