use std::fmt::Write;

fn main() {
    let mut vars: Vec<String> = std::env::vars()
        .map(|(k, v)| mask(&format!("{k}={v}")))
        .collect();
    vars.push(mask(&format!(
        "<cwd>={}",
        std::env::current_dir().unwrap().display()
    )));
    vars.sort();
    let mut text = String::new();
    for v in &vars {
        writeln!(text, "{v}").unwrap();
    }
    let out = std::env::var("OUT_DIR").unwrap();
    std::fs::write(format!("{out}/env.txt"), text).unwrap();
    println!("cargo::metadata=key=value");
    println!("cargo::metadata=multi-part=x");
    println!("cargo::rustc-env=FROM_SYS_BS=1");
}

/// Replace every store hash with `HASH`, so a dump embeds no store path.
fn mask(s: &str) -> String {
    let mut out = String::new();
    let mut rest = s;
    while let Some(i) = rest.find("/nix/store/") {
        let (head, tail) = rest.split_at(i + "/nix/store/".len());
        out.push_str(head);
        if tail.len() >= 32 {
            out.push_str("HASH");
            rest = &tail[32..];
        } else {
            rest = tail;
        }
    }
    out.push_str(rest);
    out
}
