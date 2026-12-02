//! The tools a link runs beyond the linker driver, worked out from the
//! flags that name them, so that a linking unit takes those tools as inputs
//! and none of the other packages in `nativeBuildInputs`.

use std::path::{Path, PathBuf};

/// A tool that a `-fuse-ld=` flag names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct LinkTool {
    /// The value of the flag, such as `mold`.
    pub(super) value: String,
    /// The directory a linker driver finds the tool in through `PATH`, unset
    /// when the flag names the tool by its path.
    pub(super) bin_dir: Option<String>,
    /// The tool's file, whose store path a linking unit takes as an input.
    pub(super) path: String,
}

/// The values of every `-fuse-ld=` among the link arguments in `rustflags`,
/// in order. rustc takes a link argument as `-C link-arg=<arg>` or, for
/// several separated by spaces, as `-C link-args=<args>`, with the option
/// joined to `-C` or following it.
pub(super) fn fuse_ld_values(rustflags: &[String]) -> Vec<String> {
    let mut values = Vec::new();
    let mut flags = rustflags.iter().map(String::as_str);
    while let Some(flag) = flags.next() {
        let option = match flag {
            "-C" | "--codegen" => flags.next(),
            _ => flag
                .strip_prefix("--codegen=")
                .or_else(|| flag.strip_prefix("-C")),
        };
        let Some(option) = option else { continue };
        let args: Vec<&str> = if let Some(arg) = option.strip_prefix("link-arg=") {
            vec![arg]
        } else if let Some(args) = option.strip_prefix("link-args=") {
            args.split_whitespace().collect()
        } else {
            Vec::new()
        };
        values.extend(
            args.into_iter()
                .filter_map(|arg| arg.strip_prefix("-fuse-ld="))
                .filter(|value| !value.is_empty())
                .map(str::to_string),
        );
    }
    values
}

/// The tool that `-fuse-ld=<value>` makes GCC and Clang run for an ELF
/// target. Both look a bare value up as `ld.<value>`, which `find` resolves
/// as the planner's `PATH` does, and Clang also takes the linker's path. A
/// value `find` does not know names a linker the C compiler ships, such as
/// `bfd`, which a linking unit has already.
pub(super) fn resolve(value: &str, find: impl Fn(&str) -> Option<PathBuf>) -> Option<LinkTool> {
    if Path::new(value).is_absolute() {
        return Some(LinkTool {
            value: value.to_string(),
            bin_dir: None,
            path: value.to_string(),
        });
    }
    let path = find(&format!("ld.{value}"))?;
    Some(LinkTool {
        value: value.to_string(),
        bin_dir: path.parent().map(|d| d.to_string_lossy().into_owned()),
        path: path.to_string_lossy().into_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flags(flags: &[&str]) -> Vec<String> {
        flags.iter().map(|f| f.to_string()).collect()
    }

    /// Every spelling rustc accepts for a link argument is read, and a flag
    /// that is no link argument is not.
    #[test]
    fn reads_fuse_ld_from_every_link_argument_spelling() {
        assert_eq!(
            fuse_ld_values(&flags(&["-C", "link-arg=-fuse-ld=mold"])),
            ["mold"]
        );
        assert_eq!(
            fuse_ld_values(&flags(&["-Clink-arg=-fuse-ld=lld"])),
            ["lld"]
        );
        assert_eq!(
            fuse_ld_values(&flags(&["--codegen", "link-args=-s -fuse-ld=gold"])),
            ["gold"]
        );
        assert_eq!(
            fuse_ld_values(&flags(&["--codegen=link-arg=-fuse-ld=/x/ld"])),
            ["/x/ld"]
        );
        assert!(
            fuse_ld_values(&flags(&["--cfg", "-fuse-ld=mold", "-C", "opt-level=3"])).is_empty()
        );
    }

    /// A bare value is looked up as `ld.<value>`, a path is taken as it is,
    /// and a value nothing on `PATH` answers to names no tool.
    #[test]
    fn resolves_a_value_as_the_drivers_do() {
        let find =
            |name: &str| (name == "ld.mold").then(|| PathBuf::from("/nix/store/mold/bin/ld.mold"));
        assert_eq!(
            resolve("mold", find),
            Some(LinkTool {
                value: "mold".into(),
                bin_dir: Some("/nix/store/mold/bin".into()),
                path: "/nix/store/mold/bin/ld.mold".into(),
            })
        );
        assert_eq!(
            resolve("/nix/store/lld/bin/ld.lld", find),
            Some(LinkTool {
                value: "/nix/store/lld/bin/ld.lld".into(),
                bin_dir: None,
                path: "/nix/store/lld/bin/ld.lld".into(),
            })
        );
        assert_eq!(resolve("bfd", find), None);
    }
}
