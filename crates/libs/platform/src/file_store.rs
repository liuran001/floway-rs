//! Filesystem file store under `FLOWAY_FILES_DIR`: port of
//! `platforms/node/src/fs-file-store.ts` (the `FileStore` contract of
//! `libs/platform/src/file-store.ts`).
//!
//! Keys are opaque forward-slash paths; each resolves to the same relative
//! path under the root that the Node target uses, so either binary reads the
//! other's files. The root is gateway-trusted: bodies are stored verbatim with
//! the process umask, exactly like the Node target.

use std::io;
use std::path::{Component, Path, PathBuf};

use bytes::Bytes;
use flate2::Compression;
use flate2::bufread::MultiGzDecoder;
use flate2::write::GzEncoder;
use futures_util::{Stream, StreamExt};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const READ_CHUNK_SIZE: usize = 64 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum FileStoreError {
    #[error("FsFileStore: absolute keys are not supported ({0})")]
    AbsoluteKey(String),
    #[error("FsFileStore: key escapes root ({0})")]
    EscapesRoot(String),
    #[error("FsFileStore: {key}: {source}")]
    Io {
        key: String,
        #[source]
        source: io::Error,
    },
    #[error("FsFileStore: putStream source failed for key={key}: {source}")]
    Source {
        key: String,
        #[source]
        source: io::Error,
    },
}

#[derive(Debug, Clone)]
pub struct FileStore {
    root: PathBuf,
}

/// Lexical `path.resolve`: `..` pops, `.` and empty segments vanish.
fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

impl FileStore {
    /// Resolves `root` once and creates it, like the Node constructor.
    pub fn open(root: impl AsRef<Path>) -> io::Result<Self> {
        let root = root.as_ref();
        let absolute = if root.is_absolute() {
            root.to_path_buf()
        } else {
            std::env::current_dir()?.join(root)
        };
        let root = lexical_normalize(&absolute);
        std::fs::create_dir_all(&root)?;
        Ok(Self { root })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The path a key resolves to; keys that leave the root are rejected.
    pub fn path_for(&self, key: &str) -> Result<PathBuf, FileStoreError> {
        if key.starts_with('/') || Path::new(key).is_absolute() {
            return Err(FileStoreError::AbsoluteKey(key.to_owned()));
        }
        let mut path = self.root.clone();
        for segment in key.split('/') {
            match segment {
                "" | "." => {}
                ".." => {
                    path.pop();
                }
                other => path.push(other),
            }
        }
        if path != self.root && !path.starts_with(&self.root) {
            return Err(FileStoreError::EscapesRoot(key.to_owned()));
        }
        Ok(path)
    }

    fn io(key: &str) -> impl FnOnce(io::Error) -> FileStoreError + '_ {
        move |source| FileStoreError::Io {
            key: key.to_owned(),
            source,
        }
    }

    pub async fn put(&self, key: &str, body: &[u8]) -> Result<(), FileStoreError> {
        let path = self.path_for(key)?;
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent).await.map_err(Self::io(key))?;
        }
        tokio::fs::write(&path, body).await.map_err(Self::io(key))
    }

    /// [`FileStore::put`] on the calling thread.
    pub fn put_blocking(&self, key: &str, body: &[u8]) -> Result<(), FileStoreError> {
        let path = self.path_for(key)?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(Self::io(key))?;
        }
        std::fs::write(&path, body).map_err(Self::io(key))
    }

    /// Writes a stream; a failed source or write removes the partial file.
    pub async fn put_stream<S>(&self, key: &str, body: S) -> Result<(), FileStoreError>
    where
        S: Stream<Item = io::Result<Bytes>>,
    {
        let path = self.path_for(key)?;
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent).await.map_err(Self::io(key))?;
        }
        let mut file = tokio::fs::File::create(&path).await.map_err(Self::io(key))?;
        let result = async {
            let mut body = std::pin::pin!(body);
            while let Some(chunk) = body.next().await {
                let chunk = chunk.map_err(|source| FileStoreError::Source {
                    key: key.to_owned(),
                    source,
                })?;
                file.write_all(&chunk).await.map_err(Self::io(key))?;
            }
            file.flush().await.map_err(Self::io(key))?;
            file.sync_data().await.map_err(Self::io(key))
        }
        .await;
        drop(file);
        if result.is_err() {
            // The causal error wins over a failed cleanup.
            let _ = tokio::fs::remove_file(&path).await;
        }
        result
    }

    /// Writes what `write` produces through gzip, on the calling thread. A
    /// failure removes the partial file.
    pub fn put_gzip_blocking<E: From<FileStoreError>>(
        &self,
        key: &str,
        write: impl FnOnce(&mut dyn io::Write) -> Result<(), E>,
    ) -> Result<(), E> {
        let path = self.path_for(key)?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(Self::io(key))?;
        }
        let file = std::fs::File::create(&path).map_err(Self::io(key))?;
        let mut encoder = GzEncoder::new(io::BufWriter::new(file), Compression::default());
        let result = write(&mut encoder).and_then(|()| {
            encoder
                .finish()
                .and_then(|mut file| io::Write::flush(&mut file))
                .map_err(Self::io(key))?;
            Ok(())
        });
        if result.is_err() {
            // The causal error wins over a failed cleanup.
            let _ = std::fs::remove_file(&path);
        }
        result
    }

    /// The content of a gzip file, read on the calling thread; `None` when it
    /// does not exist.
    pub fn open_gzip_blocking(&self, key: &str) -> Result<Option<impl io::Read + Send + 'static>, FileStoreError> {
        match std::fs::File::open(self.path_for(key)?) {
            Ok(file) => Ok(Some(MultiGzDecoder::new(io::BufReader::new(file)))),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(Self::io(key)(e)),
        }
    }

    pub async fn get(&self, key: &str) -> Result<Option<Bytes>, FileStoreError> {
        match tokio::fs::read(self.path_for(key)?).await {
            Ok(bytes) => Ok(Some(Bytes::from(bytes))),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(Self::io(key)(e)),
        }
    }

    /// [`FileStore::get`] on the calling thread.
    pub fn get_blocking(&self, key: &str) -> Result<Option<Vec<u8>>, FileStoreError> {
        match std::fs::read(self.path_for(key)?) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(Self::io(key)(e)),
        }
    }

    /// The first `length` bytes of a file, or all of a shorter one, read on
    /// the calling thread.
    pub fn prefix_blocking(&self, key: &str, length: u64) -> Result<Option<Vec<u8>>, FileStoreError> {
        let file = match std::fs::File::open(self.path_for(key)?) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(Self::io(key)(e)),
        };
        let mut bytes = Vec::new();
        io::Read::read_to_end(&mut io::Read::take(file, length), &mut bytes).map_err(Self::io(key))?;
        Ok(Some(bytes))
    }

    /// Streams a file in 64 KiB chunks; `None` when it does not exist.
    pub async fn get_stream(
        &self,
        key: &str,
    ) -> Result<Option<impl Stream<Item = io::Result<Bytes>> + Send + 'static>, FileStoreError> {
        let file = match tokio::fs::File::open(self.path_for(key)?).await {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(Self::io(key)(e)),
        };
        Ok(Some(futures_util::stream::try_unfold(file, |mut file| async move {
            let mut buffer = vec![0u8; READ_CHUNK_SIZE];
            let read = file.read(&mut buffer).await?;
            if read == 0 {
                return Ok(None);
            }
            buffer.truncate(read);
            Ok(Some((Bytes::from(buffer), file)))
        })))
    }

    /// Removes every key; missing files are fine (`rm --force`).
    pub async fn delete_keys(&self, keys: &[String]) -> Result<(), FileStoreError> {
        let removals = keys.iter().map(|key| async move {
            match tokio::fs::remove_file(self.path_for(key)?).await {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(Self::io(key)(e)),
            }
        });
        for result in futures_util::future::join_all(removals).await {
            result?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (tempfile::TempDir, FileStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = FileStore::open(dir.path().join("files")).unwrap();
        (dir, store)
    }

    #[test]
    fn keys_resolve_like_node_path_resolve() {
        let (_dir, store) = store();
        let root = store.root().to_path_buf();
        assert_eq!(
            store.path_for("a/b/c.json").unwrap(),
            root.join("a").join("b").join("c.json")
        );
        assert_eq!(store.path_for("a//./b").unwrap(), root.join("a").join("b"));
        assert_eq!(store.path_for("a/../b").unwrap(), root.join("b"));
        assert_eq!(store.path_for("").unwrap(), root);
        assert!(matches!(store.path_for("../x"), Err(FileStoreError::EscapesRoot(_))));
        assert!(matches!(
            store.path_for("a/../../x"),
            Err(FileStoreError::EscapesRoot(_))
        ));
        assert!(matches!(
            store.path_for("/etc/passwd"),
            Err(FileStoreError::AbsoluteKey(_))
        ));
    }

    #[tokio::test]
    async fn round_trips_and_deletes() {
        let (_dir, store) = store();
        assert!(store.get("dumps/x.gz").await.unwrap().is_none());
        store.put("dumps/x.gz", b"hello").await.unwrap();
        assert_eq!(
            store.get("dumps/x.gz").await.unwrap().unwrap(),
            Bytes::from_static(b"hello")
        );

        let big: Vec<u8> = (0..200_000u32).map(|i| i as u8).collect();
        let chunks = futures_util::stream::iter(
            big.chunks(7_000)
                .map(|c| Ok(Bytes::copy_from_slice(c)))
                .collect::<Vec<_>>(),
        );
        store.put_stream("blobs/big.bin", chunks).await.unwrap();
        let read: Vec<Bytes> = store
            .get_stream("blobs/big.bin")
            .await
            .unwrap()
            .unwrap()
            .map(Result::unwrap)
            .collect()
            .await;
        assert!(read.iter().all(|c| c.len() <= READ_CHUNK_SIZE));
        assert_eq!(read.concat(), big);

        store
            .delete_keys(&["dumps/x.gz".into(), "missing".into()])
            .await
            .unwrap();
        assert!(store.get("dumps/x.gz").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn failed_stream_leaves_no_file() {
        let (_dir, store) = store();
        let chunks = futures_util::stream::iter(vec![
            Ok(Bytes::from_static(b"part")),
            Err(io::Error::other("client went away")),
        ]);
        let error = store.put_stream("blobs/partial.bin", chunks).await.unwrap_err();
        assert!(matches!(error, FileStoreError::Source { .. }), "{error}");
        assert!(store.get("blobs/partial.bin").await.unwrap().is_none());
    }
}
