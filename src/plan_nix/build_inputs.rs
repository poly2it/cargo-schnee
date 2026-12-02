//! The packages a `lib.buildPackage` call makes available to its units,
//! gathered from its `buildInputs` and `nativeBuildInputs` as nixpkgs'
//! stdenv gathers them, by following each package's
//! `nix-support/propagated-build-inputs` and
//! `nix-support/propagated-native-build-inputs` transitively.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

/// Packages for the host, whose libraries and `.pc` files units link
/// against, and packages for the build machine, whose tools build scripts
/// run.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct BuildInputs {
    pub(crate) host: Vec<PathBuf>,
    pub(crate) native: Vec<PathBuf>,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Side {
    Host,
    Native,
}

impl BuildInputs {
    /// The packages `host_roots` and `native_roots` name, with everything
    /// they propagate. A host package's propagated build inputs are host
    /// packages and its propagated native build inputs are native ones. A
    /// native package's propagated build inputs are native too, and what it
    /// propagates natively runs on the machine that builds the build
    /// machine's tools, so it is left out, as stdenv's offsets leave it.
    pub(crate) fn gather(host_roots: &[PathBuf], native_roots: &[PathBuf]) -> Self {
        let mut inputs = Self::default();
        let mut seen: HashSet<(Side, PathBuf)> = HashSet::new();
        for root in host_roots {
            inputs.visit(root, Side::Host, &mut seen);
        }
        for root in native_roots {
            inputs.visit(root, Side::Native, &mut seen);
        }
        inputs
    }

    fn visit(&mut self, package: &Path, side: Side, seen: &mut HashSet<(Side, PathBuf)>) {
        if !seen.insert((side, package.to_path_buf())) {
            return;
        }
        match side {
            Side::Host => self.host.push(package.to_path_buf()),
            Side::Native => self.native.push(package.to_path_buf()),
        }
        for dep in propagated(package, "propagated-build-inputs") {
            self.visit(&dep, side, seen);
        }
        if side == Side::Host {
            for dep in propagated(package, "propagated-native-build-inputs") {
                self.visit(&dep, Side::Native, seen);
            }
        }
    }

    /// `lib/pkgconfig` and `share/pkgconfig` of each host package, as
    /// nixpkgs' pkg-config setup hook adds them.
    pub(crate) fn pkg_config_dirs(&self) -> Vec<String> {
        existing_dirs(&self.host, &["lib/pkgconfig", "share/pkgconfig"])
    }

    /// `lib` of each host package.
    pub(crate) fn library_dirs(&self) -> Vec<String> {
        existing_dirs(&self.host, &["lib"])
    }

    /// `bin` of each native package, which a build script finds on `PATH`.
    pub(crate) fn bin_dirs(&self) -> Vec<String> {
        existing_dirs(&self.native, &["bin"])
    }
}

/// The packages `package` lists in `nix-support/<file>`.
fn propagated(package: &Path, file: &str) -> Vec<PathBuf> {
    std::fs::read_to_string(package.join("nix-support").join(file))
        .map(|text| text.split_whitespace().map(PathBuf::from).collect())
        .unwrap_or_default()
}

fn existing_dirs(packages: &[PathBuf], subdirs: &[&str]) -> Vec<String> {
    packages
        .iter()
        .flat_map(|p| subdirs.iter().map(move |s| p.join(s)))
        .filter(|d| d.is_dir())
        .map(|d| d.to_string_lossy().into_owned())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fake package at `root/name` with the given subdirectories and
    /// `nix-support` files.
    fn package(root: &Path, name: &str, dirs: &[&str], support: &[(&str, &[&str])]) -> PathBuf {
        let path = root.join(name);
        for dir in dirs {
            std::fs::create_dir_all(path.join(dir)).unwrap();
        }
        std::fs::create_dir_all(path.join("nix-support")).unwrap();
        for (file, deps) in support {
            let text: Vec<String> = deps
                .iter()
                .map(|d| root.join(d).to_string_lossy().into_owned())
                .collect();
            std::fs::write(path.join("nix-support").join(file), text.join(" ")).unwrap();
        }
        path
    }

    /// `libx11.dev` propagates `libx11` and `xorgproto`, whose `.pc` files
    /// sit under `share/pkgconfig`, and a tool it propagates natively.
    #[test]
    fn gathers_what_inputs_propagate() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        package(root, "xorgproto", &["share/pkgconfig"], &[]);
        package(root, "libx11", &["lib"], &[]);
        package(root, "codegen", &["bin"], &[]);
        package(root, "protoc-support", &["bin"], &[]);
        let dev = package(
            root,
            "libx11-dev",
            &["lib/pkgconfig"],
            &[
                ("propagated-build-inputs", &["libx11", "xorgproto"]),
                ("propagated-native-build-inputs", &["codegen"]),
            ],
        );
        let protoc = package(
            root,
            "protobuf",
            &["bin"],
            &[
                ("propagated-build-inputs", &["protoc-support"]),
                ("propagated-native-build-inputs", &["xorgproto"]),
            ],
        );

        let inputs = BuildInputs::gather(&[dev], &[protoc]);
        let s = |name: &str, sub: &str| root.join(name).join(sub).to_string_lossy().into_owned();
        assert_eq!(
            inputs.pkg_config_dirs(),
            [
                s("libx11-dev", "lib/pkgconfig"),
                s("xorgproto", "share/pkgconfig")
            ]
        );
        // A dev output holds `lib/pkgconfig`, so its `lib` is listed too, as
        // stdenv's linker wrapper lists every input's `lib`.
        assert_eq!(
            inputs.library_dirs(),
            [s("libx11-dev", "lib"), s("libx11", "lib")]
        );
        assert_eq!(
            inputs.bin_dirs(),
            [
                s("codegen", "bin"),
                s("protobuf", "bin"),
                s("protoc-support", "bin")
            ]
        );
    }

    /// A package reached twice is listed once.
    #[test]
    fn lists_a_shared_package_once() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        package(root, "common", &["lib"], &[]);
        let a = package(root, "a", &[], &[("propagated-build-inputs", &["common"])]);
        let b = package(root, "b", &[], &[("propagated-build-inputs", &["common"])]);
        assert_eq!(BuildInputs::gather(&[a, b], &[]).library_dirs().len(), 1);
    }
}
