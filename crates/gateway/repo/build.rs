//! Embeds the Floway migration corpus (`gateway/repo/migrations/*.sql` in the
//! pinned `floway` submodule) so the binary migrates a database without any
//! file next to it.

use std::env;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

fn main() {
    let manifest_dir = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let dir = manifest_dir.join("../../../floway/gateway/repo/migrations");
    println!("cargo::rerun-if-changed={}", dir.display());

    let mut names: Vec<String> = fs::read_dir(&dir)
        .unwrap_or_else(|err| {
            panic!(
                "cannot read migrations at {}: {err}; run `git submodule update --init`",
                dir.display()
            )
        })
        .map(|entry| {
            entry
                .expect("migration dir entry")
                .file_name()
                .into_string()
                .expect("UTF-8 migration name")
        })
        .filter(|name| name.ends_with(".sql"))
        .collect();
    names.sort();
    assert!(!names.is_empty(), "no migrations found in {}", dir.display());

    verify_git_bytes(&dir, &names);

    let mut out = String::from("pub(crate) static EMBEDDED_MIGRATIONS: &[(&str, &str)] = &[\n");
    for name in &names {
        let path = dir.join(name).canonicalize().expect("canonical migration path");
        println!("cargo::rerun-if-changed={}", path.display());
        writeln!(out, "    ({name:?}, include_str!({:?})),", path_str(&path)).unwrap();
    }
    out.push_str("];\n");

    let out_path = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR")).join("migrations.rs");
    fs::write(out_path, out).expect("write migrations.rs");
}

/// The Node target executes each migration exactly as its git blob holds it,
/// and SQLite keeps `CREATE` text verbatim in `sqlite_master`. A checkout that
/// rewrote line endings (`core.autocrlf`) would embed different schema text, so
/// refuse to build unless every file hashes to its committed blob.
fn verify_git_bytes(dir: &Path, names: &[String]) {
    let git = |args: &[&str]| -> Option<String> {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .ok()?;
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
    };
    let Some(index) = git(&["ls-files", "-s", "--", "."]) else {
        println!("cargo::warning=git unavailable; skipped verifying migration bytes against their committed blobs");
        return;
    };
    let committed: std::collections::HashMap<&str, &str> = index
        .lines()
        .filter_map(|line| {
            let (meta, path) = line.split_once('\t')?;
            Some((path.rsplit('/').next()?, meta.split(' ').nth(1)?))
        })
        .collect();
    let mut args = vec!["hash-object", "--no-filters", "--"];
    args.extend(names.iter().map(String::as_str));
    let actual = git(&args).expect("git hash-object over the migration files");
    for (name, actual) in names.iter().zip(actual.lines()) {
        let expected = committed
            .get(name.as_str())
            .unwrap_or_else(|| panic!("migration {name} is not committed in the floway submodule"));
        assert!(
            *expected == actual,
            "migration {name} differs from its committed blob (line-ending conversion?); \
             run `git -C floway config core.autocrlf false && git -C floway reset --hard`"
        );
    }
}

fn path_str(path: &Path) -> String {
    path.to_str().expect("UTF-8 migration path").to_owned()
}
