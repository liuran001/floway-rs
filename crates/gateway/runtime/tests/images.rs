//! Images compressed by the Node server are found again under the same keys.

use std::sync::Arc;

use axum::body::Bytes;
use floway_gateway_repo::{MigrationSource, Repo, SqlDatabase, SystemRepoEnv, apply_migrations};
use floway_gateway_runtime::CachedImageProcessor;
use floway_images::{ImageDimensions, ImageProcessor as _};
use floway_platform::{FileStore, sha256_hex};

#[tokio::test]
async fn finds_what_the_node_server_stored() {
    let files = tempfile::tempdir().unwrap();
    let db = SqlDatabase::open_in_memory().unwrap();
    db.call(|conn| apply_migrations(conn, &MigrationSource::Embedded))
        .await
        .unwrap();
    let repo = Repo::new(db, FileStore::open(files.path()).unwrap(), Arc::new(SystemRepoEnv));
    // Not an image, so that only a stored answer can succeed.
    let picture = Bytes::from_static(b"picture");
    let hash = sha256_hex(&picture);
    repo.call(move |repo| {
        let images = repo.image_cache();
        images.put(&format!("imgwebp:{hash}:640x480:webp:q82"), b"small")?;
        images.put(&format!("imgwebp:{hash}:orig:webp:q82"), b"whole")
    })
    .await
    .unwrap();

    let images = CachedImageProcessor::new(repo);
    let size = |width, height| Some(ImageDimensions { width, height });
    let small = images.compress_to_webp(picture.clone(), size(640, 480)).await.unwrap();
    let whole = images.compress_to_webp(picture.clone(), None).await.unwrap();
    assert_eq!((&small[..], &whole[..]), (&b"small"[..], &b"whole"[..]));
    assert!(images.compress_to_webp(picture, size(64, 48)).await.is_err());
}
