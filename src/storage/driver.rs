use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use object_store::aws::AmazonS3Builder;
use object_store::path::Path as ObjectPath;
use object_store::{ObjectStore, ObjectStoreExt, PutPayload};

use crate::config::StorageConfig;
use crate::error::{AppError, AppResult};

/// Where uploaded blobs live. `put` returns the URI stored on the file row.
#[async_trait::async_trait]
pub trait Storage: Send + Sync {
    async fn put(&self, key: &str, bytes: bytes::Bytes, mime_type: &str) -> AppResult<String>;
    /// Deleting something already gone is not an error.
    async fn delete(&self, uri: &str) -> AppResult<()>;
    /// The directory downloads are served from, for drivers that keep files locally.
    fn local_root(&self) -> Option<&Path>;
}

pub fn from_config(config: &StorageConfig) -> Result<Arc<dyn Storage>, object_store::Error> {
    Ok(match config {
        StorageConfig::Local { dir } => Arc::new(LocalStorage::new(dir)),
        StorageConfig::S3 { .. } => Arc::new(S3Storage::new(config)?),
    })
}

pub struct LocalStorage {
    root: PathBuf,
}

impl LocalStorage {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        let root = root.into();
        let root = std::path::absolute(&root).unwrap_or(root);
        Self { root }
    }

    /// The file a stored key points at, or None if the key would climb out
    /// of the root (`../../.env`).
    pub fn resolve(&self, key: &str) -> Option<PathBuf> {
        let relative = Path::new(key);
        let safe = relative
            .components()
            .all(|c| matches!(c, Component::Normal(_)));
        (safe && !key.is_empty()).then(|| self.root.join(relative))
    }
}

#[async_trait::async_trait]
impl Storage for LocalStorage {
    async fn put(&self, key: &str, bytes: bytes::Bytes, _mime_type: &str) -> AppResult<String> {
        let path = self
            .resolve(key)
            .ok_or_else(|| AppError::bad_input("errors.invalid_path"))?;
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(AppError::internal)?;
        }
        tokio::fs::write(&path, &bytes)
            .await
            .map_err(AppError::internal)?;
        Ok(key.to_owned())
    }

    async fn delete(&self, uri: &str) -> AppResult<()> {
        let Some(path) = self.resolve(uri) else {
            return Ok(());
        };
        match tokio::fs::remove_file(path).await {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(AppError::internal(err)),
        }
    }

    fn local_root(&self) -> Option<&Path> {
        Some(&self.root)
    }
}

pub struct S3Storage {
    store: Box<dyn ObjectStore>,
    public_base: String,
}

impl S3Storage {
    pub fn new(config: &StorageConfig) -> Result<Self, object_store::Error> {
        let StorageConfig::S3 {
            region,
            access_key_id,
            secret_access_key,
            bucket,
            endpoint,
        } = config
        else {
            unreachable!("S3Storage needs S3 settings");
        };
        let mut builder = AmazonS3Builder::new()
            .with_region(region)
            .with_access_key_id(access_key_id)
            .with_secret_access_key(secret_access_key)
            .with_bucket_name(bucket);
        if let Some(endpoint) = endpoint {
            builder = builder
                .with_endpoint(endpoint)
                .with_virtual_hosted_style_request(false)
                .with_allow_http(endpoint.starts_with("http://"));
        }
        Ok(Self {
            store: Box::new(builder.build()?),
            public_base: public_base(bucket, endpoint.as_deref()),
        })
    }

    fn key_of<'a>(&self, uri: &'a str) -> &'a str {
        uri.strip_prefix(&self.public_base)
            .map_or(uri, |rest| rest.trim_start_matches('/'))
    }
}

/// `https://<bucket>.s3.amazonaws.com`, or `<endpoint>/<bucket>` for
/// S3-compatible services such as MinIO.
pub fn public_base(bucket: &str, endpoint: Option<&str>) -> String {
    match endpoint {
        Some(endpoint) => format!("{}/{bucket}", endpoint.trim_end_matches('/')),
        None => format!("https://{bucket}.s3.amazonaws.com"),
    }
}

#[async_trait::async_trait]
impl Storage for S3Storage {
    async fn put(&self, key: &str, bytes: bytes::Bytes, mime_type: &str) -> AppResult<String> {
        let attributes = object_store::Attributes::from_iter([(
            object_store::Attribute::ContentType,
            object_store::AttributeValue::from(mime_type.to_owned()),
        )]);
        self.store
            .put_opts(
                &ObjectPath::from(key),
                PutPayload::from_bytes(bytes),
                object_store::PutOptions {
                    attributes,
                    ..Default::default()
                },
            )
            .await
            .map_err(AppError::internal)?;
        Ok(format!("{}/{key}", self.public_base))
    }

    async fn delete(&self, uri: &str) -> AppResult<()> {
        match self.store.delete(&ObjectPath::from(self.key_of(uri))).await {
            Ok(()) | Err(object_store::Error::NotFound { .. }) => Ok(()),
            Err(err) => Err(AppError::internal(err)),
        }
    }

    fn local_root(&self) -> Option<&Path> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_keys_outside_the_root() {
        let storage = LocalStorage::new("/srv/uploads");
        assert_eq!(
            storage.resolve("general/a.png"),
            Some(PathBuf::from("/srv/uploads/general/a.png"))
        );
        for bad in [
            "../.env",
            "general/../../etc/passwd",
            "/etc/passwd",
            "",
            "./a.png",
        ] {
            assert_eq!(storage.resolve(bad), None, "{bad}");
        }
    }

    #[tokio::test]
    async fn stores_and_deletes_local_files() {
        let root = std::env::temp_dir().join(format!("uploads-{}", uuid::Uuid::now_v7()));
        let storage = LocalStorage::new(&root);

        let uri = storage
            .put(
                "docs/a.pdf",
                bytes::Bytes::from_static(b"%PDF"),
                "application/pdf",
            )
            .await
            .unwrap();
        assert_eq!(uri, "docs/a.pdf");
        assert_eq!(std::fs::read(root.join("docs/a.pdf")).unwrap(), b"%PDF");

        storage.delete(&uri).await.unwrap();
        storage.delete(&uri).await.unwrap();
        assert!(!root.join("docs/a.pdf").exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn builds_public_urls_like_the_nestjs_driver() {
        assert_eq!(public_base("media", None), "https://media.s3.amazonaws.com");
        assert_eq!(
            public_base("media", Some("http://localhost:9000/")),
            "http://localhost:9000/media"
        );
    }
}
