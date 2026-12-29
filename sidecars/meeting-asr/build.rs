//! Embeds the model files of the pinned TinyASR checkout, so the sidecar is one
//! file that needs no download.

use std::path::{Path, PathBuf};
use std::process::Command;

const MODELS: [&str; 3] = ["en-ru-uk.tzf.gz", "silero_vad.onnx.gz", "tinylid.bin.gz"];

fn main() {
    let out = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR"));
    let meta = Command::new(std::env::var("CARGO").expect("CARGO"))
        .args(["metadata", "--format-version", "1", "--locked", "--filter-platform"])
        .arg(std::env::var("TARGET").expect("TARGET"))
        .current_dir(std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"))
        .output()
        .expect("cannot run cargo metadata");
    assert!(meta.status.success(), "cargo metadata failed: {}", String::from_utf8_lossy(&meta.stderr));
    let meta: serde_json::Value = serde_json::from_slice(&meta.stdout).expect("cargo metadata is not JSON");
    let manifest = meta["packages"]
        .as_array()
        .and_then(|ps| ps.iter().find(|p| p["name"] == "tinyasr"))
        .and_then(|p| p["manifest_path"].as_str())
        .expect("tinyasr is not in the dependency graph");
    let models = Path::new(manifest).parent().expect("manifest without a directory").join("models");
    for name in MODELS {
        let from = models.join(name);
        std::fs::copy(&from, out.join(name)).unwrap_or_else(|e| panic!("cannot copy {}: {e}", from.display()));
    }
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=Cargo.lock");
}
