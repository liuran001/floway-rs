//! Build-time inputs of the single binary:
//! - the dashboard bundle (`web/dist` as made by `scripts/build-web.mjs`, or
//!   `FLOWAY_WEB_DIST_BUILD_DIR`), embedded with brotli and gzip variants
//!   precompressed so serving it costs no CPU;
//! - the Floway commit this tree is synced to, for `floway version`.

use std::env;
use std::fmt::Write as _;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use sha2::{Digest as _, Sha256};

/// Same threshold as `MIN_COMPRESS_BYTES` in `platforms/node/src/static-web.ts`.
const MIN_COMPRESS_BYTES: usize = 1024;
/// Extensions `static-web.ts` marks compressible.
const COMPRESSIBLE: &[&str] = &["css", "html", "js", "json", "map", "svg", "ttf", "txt"];
/// Deployment metadata files that are never served.
const BLOCKED: &[&str] = &["_headers", "_redirects"];

fn main() {
    let manifest_dir = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap());
    let out_dir = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let floway_dir = manifest_dir.join("../../floway");

    let commit = floway_commit(&floway_dir);
    println!(
        "cargo::rustc-env=FLOWAY_SYNCED_COMMIT={}",
        commit.as_deref().unwrap_or("unknown")
    );

    println!("cargo::rerun-if-env-changed=FLOWAY_WEB_DIST_BUILD_DIR");
    let dist = match env::var_os("FLOWAY_WEB_DIST_BUILD_DIR") {
        Some(dir) => {
            let dir = PathBuf::from(dir);
            assert!(
                dir.is_dir(),
                "FLOWAY_WEB_DIST_BUILD_DIR={} is not a directory",
                dir.display()
            );
            Some(dir)
        }
        None => built_dashboard(&manifest_dir.join("../../web"), commit.as_deref()),
    };
    embed_web(dist.as_deref(), &out_dir);
}

/// The bundle in `web/dist`, which must be of the pinned commit and patch.
fn built_dashboard(web: &Path, commit: Option<&str>) -> Option<PathBuf> {
    let dist = web.join("dist");
    for input in [dist.join("floway-commit"), web.join("dashboard.patch")] {
        println!("cargo::rerun-if-changed={}", input.display());
    }
    let built_from = fs::read_to_string(dist.join("floway-commit")).ok()?;
    let same_patch = fs::read(dist.join("dashboard.patch")).ok() == fs::read(web.join("dashboard.patch")).ok();
    assert!(
        commit.is_none_or(|commit| commit == built_from) && same_patch,
        "web/dist is out of date; run `node scripts/build-web.mjs`"
    );
    Some(dist.join("client"))
}

fn embed_web(dist: Option<&Path>, out_dir: &Path) {
    let mut out = String::new();
    let Some(dist) = dist else {
        println!(
            "cargo::warning=web/dist not found (scripts/build-web.mjs makes it); the binary will answer dashboard pages with 503"
        );
        out.push_str("pub(crate) static WEB_ASSETS: &[EmbeddedAsset] = &[];\n");
        fs::write(out_dir.join("web_assets.rs"), out).unwrap();
        return;
    };
    let dist = dist.canonicalize().unwrap();
    println!("cargo::rerun-if-changed={}", dist.display());

    let mut files = Vec::new();
    collect(&dist, &dist, &mut files);
    // The Node server image copies the repository LICENSE into the dashboard
    // root (`docker/Dockerfile`), so `/LICENSE` is part of the served surface.
    let license = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap())
        .join("../../floway/LICENSE")
        .canonicalize()
        .ok();
    let mut extra: Vec<(String, PathBuf)> = Vec::new();
    if !files.iter().any(|f| f == "LICENSE")
        && let Some(license) = license
    {
        files.push("LICENSE".to_owned());
        extra.push(("LICENSE".to_owned(), license));
    }
    files.sort();

    let compressed_dir = out_dir.join("web");
    fs::create_dir_all(&compressed_dir).unwrap();

    out.push_str("pub(crate) static WEB_ASSETS: &[EmbeddedAsset] = &[\n");
    for (index, rel) in files.iter().enumerate() {
        let path = extra
            .iter()
            .find(|(name, _)| name == rel)
            .map_or_else(|| dist.join(rel), |(_, path)| path.clone());
        println!("cargo::rerun-if-changed={}", path.display());
        let raw = fs::read(&path).unwrap();
        let sha256 = hex(&Sha256::digest(&raw));
        // `fileTypeFor`: a file named LICENSE is plain text wherever it sits;
        // everything else is typed by extension.
        let base = rel.rsplit('/').next().unwrap_or(rel);
        let ext = base
            .rsplit_once('.')
            .map(|(_, ext)| ext.to_ascii_lowercase())
            .unwrap_or_default();
        let compressible = base == "LICENSE" || COMPRESSIBLE.contains(&ext.as_str());
        let (raw_bytes, br, gzip) = if compressible && raw.len() >= MIN_COMPRESS_BYTES {
            let br_path = compressed_dir.join(format!("{index}.br"));
            let gz_path = compressed_dir.join(format!("{index}.gz"));
            write_brotli(&raw, &br_path);
            write_gzip(&raw, &gz_path);
            // The file itself is the gzip variant unpacked.
            (
                "None".to_owned(),
                format!("Some(include_bytes!({:?}))", s(&br_path)),
                format!("Some(include_bytes!({:?}))", s(&gz_path)),
            )
        } else {
            (
                format!("Some(include_bytes!({:?}))", s(&path)),
                "None".to_owned(),
                "None".to_owned(),
            )
        };
        writeln!(
            out,
            "    EmbeddedAsset {{ path: {rel:?}, sha256: {sha256:?}, len: {}, raw: {raw_bytes}, br: {br}, gzip: {gzip} }},",
            raw.len()
        )
        .unwrap();
    }
    out.push_str("];\n");
    fs::write(out_dir.join("web_assets.rs"), out).unwrap();
}

fn collect(root: &Path, dir: &Path, files: &mut Vec<String>) {
    for entry in fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        if entry.file_type().unwrap().is_dir() {
            collect(root, &path, files);
            continue;
        }
        let rel = path
            .strip_prefix(root)
            .unwrap()
            .components()
            .map(|c| c.as_os_str().to_str().unwrap())
            .collect::<Vec<_>>()
            .join("/");
        if BLOCKED.contains(&rel.to_ascii_lowercase().as_str()) {
            continue;
        }
        files.push(rel);
    }
}

fn write_brotli(raw: &[u8], path: &Path) {
    let file = fs::File::create(path).unwrap();
    // Offline precompression, so the slowest, densest setting.
    let mut writer = brotli::CompressorWriter::new(file, 64 * 1024, 11, 22);
    writer.write_all(raw).unwrap();
    writer.flush().unwrap();
}

fn write_gzip(raw: &[u8], path: &Path) {
    let file = fs::File::create(path).unwrap();
    let mut encoder = flate2::write::GzEncoder::new(file, flate2::Compression::best());
    encoder.write_all(raw).unwrap();
    encoder.finish().unwrap();
}

fn floway_commit(floway_dir: &Path) -> Option<String> {
    let git = |args: &[&str]| {
        Command::new("git")
            .arg("-C")
            .arg(floway_dir)
            .args(args)
            .output()
            .ok()
            .filter(|out| out.status.success())
            .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_owned())
    };
    if let Some(git_dir) = git(&["rev-parse", "--absolute-git-dir"]) {
        println!("cargo::rerun-if-changed={git_dir}/HEAD");
    }
    git(&["rev-parse", "HEAD"])
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::with_capacity(bytes.len() * 2), |mut acc, b| {
        write!(acc, "{b:02x}").unwrap();
        acc
    })
}

fn s(path: &Path) -> &str {
    path.to_str().expect("UTF-8 path")
}
