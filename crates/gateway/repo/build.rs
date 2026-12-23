//! Embeds `migrations/*.sql` so the binary migrates a database without any file
//! next to it. They are Floway's own (`gateway/repo/migrations`), byte for byte:
//! SQLite keeps `CREATE` text verbatim in `sqlite_master`, and databases move
//! between the two servers.

use std::env;
use std::fmt::Write as _;
use std::fs;
use std::path::PathBuf;

fn main() {
    let manifest_dir = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let dir = manifest_dir.join("migrations");
    println!("cargo::rerun-if-changed={}", dir.display());

    let mut names: Vec<String> = fs::read_dir(&dir)
        .unwrap_or_else(|err| panic!("cannot read migrations at {}: {err}", dir.display()))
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

    let mut out = String::from("pub(crate) static EMBEDDED_MIGRATIONS: &[(&str, &str)] = &[\n");
    for name in &names {
        let path = dir.join(name);
        let path = path.to_str().expect("UTF-8 migration path");
        let text = fs::read(path).expect("read a migration");
        assert!(
            !text.contains(&b'\r'),
            "migration {name} was checked out with other line endings"
        );
        println!("cargo::rerun-if-changed={path}");
        writeln!(out, "    ({name:?}, include_str!({path:?})),").unwrap();
    }
    out.push_str("];\n");

    let out_path = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR")).join("migrations.rs");
    fs::write(out_path, out).expect("write migrations.rs");
}
