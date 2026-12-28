//! Finds out which edge-client API the crate builds against, so that one source builds against both
//! edge-client `main` and the revision the latest gnosis_vpn-client release ships (the `old-edge`
//! nightly leg). See "Cross-version legs" in `docs/test-matrix.md`.

use std::{env, error::Error, fs, path::Path, process::Command};

/// A `cfg`, the start of an item in edge-client's source, and text inside that item. The `cfg` is
/// set when the item contains the text, so a field, an argument or a return type can be told apart.
/// Read from the source because edge-client changes its API without changing its version.
const PROBES: &[(&str, &str, &str)] = &[
    // hoprnet/edge-client#321
    (
        "edgli_pix_pool_id",
        "pub struct PixEntryConfig {",
        "pub pool_id:",
    ),
];

fn main() -> Result<(), Box<dyn Error>> {
    println!("cargo::rerun-if-changed=build.rs");
    println!("cargo::rerun-if-changed=Cargo.toml");
    println!("cargo::rerun-if-changed=Cargo.lock");

    let edgli = edgli_sources()?;
    for (cfg, item, text) in PROBES {
        println!("cargo::rustc-check-cfg=cfg({cfg})");
        let found = item_contains(&edgli, item, text)
            .ok_or_else(|| format!("edge-client has no `{item}`: update the {cfg} probe"))?;
        if found {
            println!("cargo::rustc-cfg={cfg}");
        }
    }
    Ok(())
}

/// The sources of the edgli that cargo resolved for this build.
fn edgli_sources() -> Result<Vec<String>, Box<dyn Error>> {
    let out = Command::new(env::var("CARGO")?)
        .args(["metadata", "--format-version=1", "--locked"])
        .args(["--filter-platform", &env::var("TARGET")?])
        .current_dir(env::var("CARGO_MANIFEST_DIR")?)
        .output()?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).into());
    }
    let metadata: serde_json::Value = serde_json::from_slice(&out.stdout)?;
    let manifest = metadata["packages"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|package| package["name"] == "edgli")
        .and_then(|package| package["manifest_path"].as_str())
        .ok_or("cargo metadata names no edgli")?;
    let mut sources = Vec::new();
    read_sources(&Path::new(manifest).with_file_name("src"), &mut sources)?;
    Ok(sources)
}

fn read_sources(dir: &Path, sources: &mut Vec<String>) -> std::io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path.is_dir() {
            read_sources(&path, sources)?;
        } else if path.extension().is_some_and(|extension| extension == "rs") {
            sources.push(fs::read_to_string(path)?);
        }
    }
    Ok(())
}

/// Whether an item starting with `item` has `text` outside its comments; `None` without such an item.
fn item_contains(sources: &[String], item: &str, text: &str) -> Option<bool> {
    let mut items = sources
        .iter()
        .filter_map(|source| source.find(item).map(|start| &source[start..]))
        .filter_map(|rest| rest.split("\n}").next())
        .peekable();
    items.peek()?;
    Some(items.any(|body| {
        body.lines()
            .any(|line| !line.trim_start().starts_with("//") && line.contains(text))
    }))
}
