//! Where the Node target's FsFileStore puts each key (generated on Linux by
//! `scripts/golden/file-store.mts`); the binary must resolve keys identically.

use floway_platform::FileStore;
use serde_json::Value;

#[test]
fn keys_map_to_the_same_paths_as_node() {
    let golden: Value = serde_json::from_str(include_str!("file-store-keys.generated.json")).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let store = FileStore::open(dir.path().join("files")).unwrap();
    let vectors = golden["vectors"].as_array().unwrap();
    assert!(vectors.len() > 10);
    for v in vectors {
        let key = v["key"].as_str().unwrap();
        match (store.path_for(key), v.get("segments")) {
            (Ok(path), Some(segments)) => {
                let relative: Vec<String> = path
                    .strip_prefix(store.root())
                    .unwrap()
                    .components()
                    .map(|c| c.as_os_str().to_string_lossy().into_owned())
                    .collect();
                let expected: Vec<String> = serde_json::from_value(segments.clone()).unwrap();
                // Colons are not valid in Windows file names; the deployment is Linux.
                if cfg!(windows) && key.contains(':') {
                    continue;
                }
                assert_eq!(relative, expected, "key {key:?}");
            }
            (Err(error), None) => assert_eq!(error.to_string(), v["error"].as_str().unwrap(), "key {key:?}"),
            (actual, _) => panic!("key {key:?}: expected {v}, got {actual:?}"),
        }
    }
}
