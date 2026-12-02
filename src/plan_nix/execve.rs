//! Bash invocations for unit builders whose script can outgrow one `execve`
//! string.
//!
//! Linux refuses an argument or environment string of `MAX_ARG_STRLEN`
//! bytes or more with `E2BIG`. What counts is the length after the store
//! has rewritten each input's placeholder to its realised path, which is
//! usually longer. Anything that fits is passed on as it is, so the
//! derivations of builds that already work keep their paths.

use super::derivation::downstream_placeholder;
use anyhow::{Context, Result};
use std::collections::HashMap;

type Map = serde_json::Map<String, serde_json::Value>;

/// The size in bytes, terminating NUL included, past which Linux refuses
/// a single `execve` argument or environment string with `E2BIG`.
pub(super) const MAX_ARG_STRLEN: usize = 32 * 4096;

/// Room for an attribute name, the `=` and the NUL next to a piece.
const PIECE_BUDGET: usize = MAX_ARG_STRLEN - 64;

/// Bash's arguments for running `script`. A script that fits is passed to
/// `-c` as it is. A longer one goes into `schneeScript<i>` attributes of
/// `env`, which the `-c` program joins and unsets before it evaluates the
/// result, so that rustc does not inherit them.
///
/// The script cannot move into a store file, because the store rewrites
/// placeholders only in the builder, the arguments and the environment.
/// Structured attributes would lift the limit too, but every unit would
/// then have to export its compiler environment from `.attrs.sh`.
pub(super) fn bash_args(script: String, input_drvs: &Map, env: &mut Map) -> Result<Vec<String>> {
    let resolved = resolved_placeholder_lens(input_drvs.keys())?;
    if resolved_len(&script, &resolved) < MAX_ARG_STRLEN {
        return Ok(vec!["-c".into(), script]);
    }
    let parts = spread("schneeScript", &script, &resolved, env)?;
    let joined: String = parts.iter().map(|n| format!("${n}")).collect();
    Ok(vec![
        "-c".into(),
        format!(
            "__schnee_script=\"{joined}\"; unset {}; eval \"$__schnee_script\"",
            parts.join(" ")
        ),
    ])
}

/// Split `value` into `<prefix><i>` attributes of `env` and return their
/// names in order.
fn spread(
    prefix: &str,
    value: &str,
    resolved: &HashMap<String, usize>,
    env: &mut Map,
) -> Result<Vec<String>> {
    split_at_spaces(value, resolved)?
        .into_iter()
        .enumerate()
        .map(|(i, piece)| {
            let name = format!("{prefix}{i}");
            anyhow::ensure!(
                !env.contains_key(&name),
                "derivation attribute {name} is already set"
            );
            env.insert(name.clone(), piece.into());
            Ok(name)
        })
        .collect()
}

/// The length of the realised output path that replaces each input
/// derivation's placeholder.
fn resolved_placeholder_lens<'a>(
    drvs: impl Iterator<Item = &'a String>,
) -> Result<HashMap<String, usize>> {
    let store_dir = super::store_paths::store_dir();
    drvs.map(|drv| {
        let name = drv
            .rsplit('/')
            .next()
            .and_then(|base| base.get(33..))
            .with_context(|| format!("malformed derivation path {drv}"))?;
        let name = name.strip_suffix(".drv").unwrap_or(name);
        let path_len = store_dir.len() + "/".len() + 32 + "-".len() + name.len();
        Ok((downstream_placeholder(drv, "out")?, path_len))
    })
    .collect()
}

/// The length of `s` once every placeholder in `resolved` is rewritten.
fn resolved_len(s: &str, resolved: &HashMap<String, usize>) -> usize {
    const PLACEHOLDER_LEN: usize = 53;
    s.match_indices('/')
        .filter_map(|(i, _)| resolved.get(s.get(i..i + PLACEHOLDER_LEN)?))
        .fold(s.len(), |len, path_len| len - PLACEHOLDER_LEN + path_len)
}

/// `s` split after spaces and newlines into pieces that each resolve to
/// fewer than `PIECE_BUDGET` bytes. A placeholder holds neither, so no
/// piece cuts one.
fn split_at_spaces(s: &str, resolved: &HashMap<String, usize>) -> Result<Vec<String>> {
    let mut pieces = vec![String::new()];
    let mut piece_len = 0;
    for word in s.split_inclusive([' ', '\n']) {
        let word_len = resolved_len(word, resolved);
        anyhow::ensure!(
            word_len < PIECE_BUDGET,
            "a {word_len} byte word of a builder exceeds the {PIECE_BUDGET} byte execve limit"
        );
        if piece_len + word_len >= PIECE_BUDGET {
            pieces.push(String::new());
            piece_len = 0;
        }
        pieces.last_mut().expect("starts non-empty").push_str(word);
        piece_len += word_len;
    }
    Ok(pieces)
}

/// Builders resolved the way the store resolves them, for tests to measure
/// and run.
#[cfg(test)]
pub(super) mod testing {
    use super::MAX_ARG_STRLEN;
    use std::collections::HashMap;
    use std::path::Path;
    use std::process::{Command, Output};

    /// `json` with each input derivation's placeholder rewritten to a
    /// realised path of the length the store would give it.
    pub(in crate::plan_nix) fn resolved(json: &serde_json::Value) -> serde_json::Value {
        let inputs: HashMap<String, String> = json["inputDrvs"]
            .as_object()
            .unwrap()
            .keys()
            .map(|drv| {
                let name = &drv["/nix/store/".len() + 33..drv.len() - ".drv".len()];
                (drv.clone(), format!("/nix/store/{}-{name}", "e".repeat(32)))
            })
            .collect();
        crate::plan_nix::realise::resolve(json, &inputs).unwrap()
    }

    /// The variables Nix sets for the builder of the resolved `json`, with
    /// `$out` at `out`. A builder with structured attributes gets the paths
    /// of `.attrs.sh` and `.attrs.json` in `dir` instead of its attributes,
    /// written as Nix's `StructuredAttrs::writeShell` writes them.
    fn builder_env(resolved: &serde_json::Value, out: &Path, dir: &Path) -> Vec<(String, String)> {
        let env = resolved["env"].as_object().unwrap();
        let out = out.to_string_lossy().into_owned();
        let Some(attrs) = env.get("__json") else {
            return env
                .iter()
                .map(|(k, v)| (k.clone(), v.as_str().unwrap().to_string()))
                .chain([("out".to_string(), out)])
                .collect();
        };
        let mut attrs: serde_json::Value = serde_json::from_str(attrs.as_str().unwrap()).unwrap();
        attrs["outputs"] = serde_json::json!({"out": out});
        let quote = |v: &serde_json::Value| match v {
            serde_json::Value::String(s) => Some(format!("'{}'", s.replace('\'', "'\\''"))),
            serde_json::Value::Bool(b) => Some(if *b { "1" } else { "" }.to_string()),
            _ => None,
        };
        let mut sh = String::new();
        for (key, value) in attrs.as_object().unwrap() {
            if let Some(q) = quote(value) {
                sh.push_str(&format!("declare {key}={q}\n"));
            } else if let Some(items) = value.as_array() {
                let items: Option<Vec<String>> = items.iter().map(quote).collect();
                if let Some(items) = items {
                    let items: String = items.iter().map(|q| format!("{q} ")).collect();
                    sh.push_str(&format!("declare -a {key}=({items})\n"));
                }
            } else if let Some(entries) = value.as_object() {
                let entries: Option<String> = entries
                    .iter()
                    .map(|(k, v)| Some(format!("['{k}']={} ", quote(v)?)))
                    .collect();
                if let Some(entries) = entries {
                    sh.push_str(&format!("declare -A {key}=({entries})\n"));
                }
            }
        }
        let sh_file = dir.join(".attrs.sh");
        let json_file = dir.join(".attrs.json");
        std::fs::write(&sh_file, sh).unwrap();
        std::fs::write(&json_file, attrs.to_string()).unwrap();
        vec![
            (
                "NIX_ATTRS_SH_FILE".into(),
                sh_file.to_string_lossy().into_owned(),
            ),
            (
                "NIX_ATTRS_JSON_FILE".into(),
                json_file.to_string_lossy().into_owned(),
            ),
        ]
    }

    /// Panics unless every argument and environment string Nix would pass
    /// the resolved builder of `json` fits one `execve` string.
    pub(in crate::plan_nix) fn assert_fits_execve(json: &serde_json::Value) {
        let resolved = resolved(json);
        let dir = tempfile::tempdir().unwrap();
        let args = resolved["args"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a.as_str().unwrap().to_string());
        let env = builder_env(&resolved, &dir.path().join("out"), dir.path())
            .into_iter()
            .map(|(k, v)| format!("{k}={v}"));
        for s in args.chain(env) {
            assert!(s.len() < MAX_ARG_STRLEN, "{} bytes: {}…", s.len(), &s[..80]);
        }
    }

    /// Run the resolved builder of `json` with `$out` at `out` and nothing
    /// else in its environment, as Nix would.
    pub(in crate::plan_nix) fn run_resolved(json: &serde_json::Value, out: &Path) -> Output {
        let resolved = resolved(json);
        let dir = tempfile::tempdir().unwrap();
        Command::new(resolved["builder"].as_str().unwrap())
            .args(
                resolved["args"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|a| a.as_str().unwrap()),
            )
            .env_clear()
            .envs(builder_env(&resolved, out, dir.path()))
            .output()
            .unwrap()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn drv(name: &str) -> String {
        format!("/nix/store/{}-{name}.drv", "d".repeat(32))
    }

    /// A script that fits keeps its `-c` form, so the derivation does not
    /// move.
    #[test]
    fn fitting_script_is_unchanged() {
        let mut env = Map::new();
        let args = bash_args("echo hi".into(), &Map::new(), &mut env).unwrap();
        assert_eq!(args, ["-c", "echo hi"]);
        assert!(env.is_empty());
    }

    #[test]
    fn resolved_len_counts_realised_paths() {
        let d = drv("crate-1.0.0");
        let ph = downstream_placeholder(&d, "out").unwrap();
        let resolved = resolved_placeholder_lens([d].iter()).unwrap();
        let realised = format!("/nix/store/{}-crate-1.0.0", "e".repeat(32));
        let s = format!("--extern x={ph}/libx.rlib -L dependency={ph}");
        assert_eq!(resolved_len(&s, &resolved), s.replace(&ph, &realised).len());
    }
}
