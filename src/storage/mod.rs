pub mod driver;
pub mod rest;

use async_graphql::{Context, Enum, InputObject, Object, SimpleObject};
use serde::Serialize;
use sqlx::AssertSqlSafe;
use sqlx::{FromRow, PgPool, Postgres, QueryBuilder};

use crate::app::AppState;
use crate::common::{
    BaseFilter, DateRangeInput, Filter, OrderDirection, Page, Paginated, PaginationInput,
    Timestamp, new_unique_id, soft_delete,
};
use crate::error::{AppError, AppResult, ErrorCode};
use crate::graphql::CtxExt;
use crate::list_response;
use crate::permissions::keys;
use crate::rate_limit::Tier;

pub use driver::{LocalStorage, S3Storage, Storage};

pub const MAX_FILE_SIZE: usize = 10 * 1024 * 1024;
pub const MAX_BULK_FILES: usize = 10;

/// The upload allowlist. The stored extension comes from the validated MIME
/// type, never from the client's filename, so `avatar.png.html` cannot land
/// as HTML. SVG is left out on purpose: it can carry scripts.
pub const ALLOWED_MIME_TYPES: &[(&str, &str)] = &[
    ("image/jpeg", ".jpg"),
    ("image/png", ".png"),
    ("image/gif", ".gif"),
    ("image/webp", ".webp"),
    ("application/pdf", ".pdf"),
    ("text/csv", ".csv"),
    (
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        ".xlsx",
    ),
    (
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        ".docx",
    ),
];

/// Served inline; everything else is sent as an attachment.
pub const INLINE_MIME_TYPES: &[&str] = &[
    "image/jpeg",
    "image/png",
    "image/gif",
    "image/webp",
    "application/pdf",
];

pub fn extension_for(mime: &str) -> Option<&'static str> {
    ALLOWED_MIME_TYPES
        .iter()
        .find(|(m, _)| *m == mime)
        .map(|(_, ext)| *ext)
}

pub fn mime_for_extension(ext: &str) -> Option<&'static str> {
    ALLOWED_MIME_TYPES
        .iter()
        .find(|(_, e)| e.eq_ignore_ascii_case(ext))
        .map(|(m, _)| *m)
}

/// Keeps a caller-supplied folder to safe path segments.
pub fn safe_folder(folder: &str) -> String {
    let cleaned: String = folder
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '_' | '-'))
        .collect();
    let joined = cleaned
        .split('/')
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("/");
    if joined.is_empty() {
        "general".to_owned()
    } else {
        joined
    }
}

#[derive(SimpleObject, FromRow, Serialize, Debug, Clone, PartialEq, Eq, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct FileEntity {
    #[graphql(skip)]
    #[serde(skip)]
    pub id: i32,
    pub unique_id: String,
    pub filename: String,
    pub mime_type: String,
    pub size: i32,
    pub uri: String,
    pub is_active: bool,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
}

pub const FILE_COLUMNS: &str = "f.id, f.unique_id, f.filename, f.mime_type, f.size, f.uri, f.is_active, f.created_at, f.updated_at";

list_response!(FileListResponse, FileEntity);

#[derive(Enum, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FileOrderField {
    Filename,
    Size,
    #[default]
    CreatedAt,
}

#[derive(InputObject, Debug, Clone, Copy, Default)]
pub struct FileOrderInput {
    #[graphql(default)]
    pub field: FileOrderField,
    #[graphql(default)]
    pub direction: OrderDirection,
}

#[derive(InputObject, Debug, Clone, Default)]
pub struct FileFilterInput {
    pub unique_id: Option<String>,
    pub is_active: Option<bool>,
    pub is_deleted: Option<bool>,
    pub created_at: Option<DateRangeInput>,
    pub updated_at: Option<DateRangeInput>,
    pub filename: Option<String>,
    pub mime_type: Option<String>,
}

pub async fn find(db: &PgPool, unique_id: &str) -> AppResult<Option<FileEntity>> {
    Ok(sqlx::query_as::<_, FileEntity>(AssertSqlSafe(format!(
        "SELECT {FILE_COLUMNS} FROM files f WHERE f.unique_id = $1 AND f.is_deleted = false"
    )))
    .bind(unique_id)
    .fetch_optional(db)
    .await?)
}

pub async fn require(db: &PgPool, unique_id: &str) -> AppResult<FileEntity> {
    find(db, unique_id)
        .await?
        .ok_or_else(|| AppError::not_found("File", unique_id))
}

pub struct Upload {
    pub filename: String,
    pub mime_type: String,
    pub bytes: bytes::Bytes,
}

/// Checks type and size, stores the blob, then records it.
pub async fn upload(
    state: &AppState,
    file: Upload,
    folder: &str,
    uploader: i32,
) -> AppResult<FileEntity> {
    let ext = extension_for(&file.mime_type).ok_or_else(|| {
        AppError::bad_input("errors.unsupported_file_type").details(serde_json::json!({
            "mimeType": file.mime_type,
            "allowed": ALLOWED_MIME_TYPES.iter().map(|(m, _)| *m).collect::<Vec<_>>(),
        }))
    })?;
    if file.bytes.len() > MAX_FILE_SIZE {
        return Err(file_too_large(&file.filename));
    }

    let key = format!("{}/{}{ext}", safe_folder(folder), uuid::Uuid::new_v4());
    let uri = state
        .storage
        .put(&key, file.bytes.clone(), &file.mime_type)
        .await?;
    let size = i32::try_from(file.bytes.len()).map_err(|_| file_too_large(&file.filename))?;

    let now = Timestamp::now();
    let row = sqlx::query_as::<_, FileEntity>(AssertSqlSafe(format!(
        "INSERT INTO files AS f (unique_id, filename, mime_type, size, uri, created_by_id, updated_at) \
         VALUES ($1, $2, $3, $4, $5, $6, $7) RETURNING {FILE_COLUMNS}"
    )))
    .bind(new_unique_id())
    .bind(&file.filename)
    .bind(&file.mime_type)
    .bind(size)
    .bind(&uri)
    .bind(uploader)
    .bind(now)
    .fetch_one(&state.db)
    .await;
    match row {
        Ok(row) => Ok(row),
        Err(err) => {
            if let Err(cleanup) = state.storage.delete(&uri).await {
                tracing::warn!(error = %cleanup, uri, "could not remove an orphaned upload");
            }
            Err(err.into())
        }
    }
}

pub fn file_too_large(filename: &str) -> AppError {
    AppError::new(ErrorCode::PayloadTooLarge)
        .message("errors.file_too_large")
        .arg("maxMb", MAX_FILE_SIZE / (1024 * 1024))
        .details(serde_json::json!({ "filename": filename, "maxBytes": MAX_FILE_SIZE }))
}

/// Removes the blob and soft-deletes the record.
pub async fn delete(state: &AppState, unique_id: &str, actor: Option<i32>) -> AppResult<()> {
    let file = require(&state.db, unique_id).await?;
    state.storage.delete(&file.uri).await?;
    soft_delete(&state.db, "files", unique_id, actor).await?;
    Ok(())
}

pub async fn delete_by_id(state: &AppState, id: i32, actor: Option<i32>) -> AppResult<()> {
    let unique_id: Option<String> =
        sqlx::query_scalar("SELECT unique_id FROM files WHERE id = $1 AND is_deleted = false")
            .bind(id)
            .fetch_optional(&state.db)
            .await?;
    match unique_id {
        Some(unique_id) => delete(state, &unique_id, actor).await,
        None => Ok(()),
    }
}

/// Hard-deletes soft-deleted file rows past the cutoff. Each blob goes through
/// the driver, and one failing row does not stop the rest.
pub async fn purge_soft_deleted_before(state: &AppState, cutoff: Timestamp) -> AppResult<u64> {
    let files: Vec<(i32, String)> =
        sqlx::query_as("SELECT id, uri FROM files WHERE is_deleted = true AND deleted_at < $1")
            .bind(cutoff)
            .fetch_all(&state.db)
            .await?;
    let mut purged = 0;
    for (id, uri) in files {
        let removed = async {
            state.storage.delete(&uri).await?;
            sqlx::query("DELETE FROM files WHERE id = $1")
                .bind(id)
                .execute(&state.db)
                .await?;
            AppResult::Ok(())
        }
        .await;
        match removed {
            Ok(()) => purged += 1,
            Err(err) => {
                tracing::warn!(error = %err, file_id = id, "could not purge file; will retry next run")
            }
        }
    }
    Ok(purged)
}

fn push_where(qb: &mut QueryBuilder<Postgres>, filter: &FileFilterInput) {
    Filter::audited(qb, "f")
        .base(&BaseFilter {
            unique_id: filter.unique_id.as_deref(),
            is_active: filter.is_active,
            is_deleted: filter.is_deleted,
            created_at: filter.created_at,
            updated_at: filter.updated_at,
        })
        .contains("filename", filter.filename.as_deref())
        .contains("mime_type", filter.mime_type.as_deref());
}

pub async fn list(
    db: &PgPool,
    filter: &FileFilterInput,
    order: FileOrderInput,
    page: Page,
) -> AppResult<Paginated<FileEntity>> {
    let mut select = QueryBuilder::new(format!("SELECT {FILE_COLUMNS} FROM files f"));
    push_where(&mut select, filter);
    let column = match order.field {
        FileOrderField::Filename => "filename",
        FileOrderField::Size => "size",
        FileOrderField::CreatedAt => "created_at",
    };
    let dir = order.direction.sql();
    select.push(format_args!(" ORDER BY f.{column} {dir}, f.id {dir}"));
    page.push_limit(&mut select);

    let mut count = QueryBuilder::new("SELECT count(*) FROM files f");
    push_where(&mut count, filter);

    let (rows, total) = tokio::try_join!(
        select.build_query_as::<FileEntity>().fetch_all(db),
        count.build_query_scalar::<i64>().fetch_one(db),
    )?;
    Ok(page.wrap(rows, total))
}

#[derive(Default)]
pub struct StorageQuery;

#[Object]
impl StorageQuery {
    async fn get_files(
        &self,
        ctx: &Context<'_>,
        pagination: Option<PaginationInput>,
        filter: Option<FileFilterInput>,
        order_by: Option<FileOrderInput>,
    ) -> AppResult<FileListResponse> {
        ctx.rate_limit(Tier::List, "getFiles", None).await?;
        ctx.require(keys::FILES_READ, &[]).await?;
        let page = Page::from_input(pagination)?;
        let filter = filter.unwrap_or_default();
        Ok(
            list(&ctx.state().db, &filter, order_by.unwrap_or_default(), page)
                .await?
                .into(),
        )
    }

    async fn get_file(&self, ctx: &Context<'_>, unique_id: String) -> AppResult<FileEntity> {
        ctx.require(keys::FILES_READ, &[]).await?;
        require(&ctx.state().db, &unique_id).await
    }
}

#[derive(Default)]
pub struct StorageMutation;

#[Object]
impl StorageMutation {
    async fn delete_file(&self, ctx: &Context<'_>, unique_id: String) -> AppResult<bool> {
        let actor = ctx.require(keys::FILES_DELETE, &[]).await?.id;
        delete(ctx.state(), &unique_id, Some(actor)).await?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn derives_extensions_from_the_mime_type_only() {
        assert_eq!(extension_for("image/png"), Some(".png"));
        assert_eq!(extension_for("text/html"), None);
        assert_eq!(extension_for("image/svg+xml"), None);
        assert_eq!(mime_for_extension(".PDF"), Some("application/pdf"));
    }

    #[test]
    fn keeps_folders_inside_the_uploads_root() {
        assert_eq!(safe_folder("avatars"), "avatars");
        assert_eq!(safe_folder("../../etc"), "etc");
        assert_eq!(safe_folder("a/./b/../c"), "a/b/c");
        assert_eq!(safe_folder("..."), "general");
        assert_eq!(safe_folder(""), "general");
        assert_eq!(safe_folder("/abs//path/"), "abs/path");
    }
}
