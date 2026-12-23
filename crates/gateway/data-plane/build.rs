//! Packs the Codex model catalog (Floway's
//! `gateway/data-plane/src/codex/catalog/bundled.json`), which is read once.

use std::env;
use std::fs;
use std::path::PathBuf;

fn main() {
    let manifest_dir = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let out_dir = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR"));
    let path = manifest_dir.join("assets/codex-catalog.json");
    println!("cargo::rerun-if-changed={}", path.display());

    let text =
        fs::read(&path).unwrap_or_else(|err| panic!("cannot read the Codex catalog at {}: {err}", path.display()));
    let mut packed = Vec::new();
    let params = brotli::enc::BrotliEncoderParams {
        quality: 11,
        lgwin: 22,
        ..Default::default()
    };
    brotli::BrotliCompress(&mut &text[..], &mut packed, &params).expect("compressing to memory");
    fs::write(out_dir.join("codex_catalog.br"), packed).expect("write the packed catalog");
}
