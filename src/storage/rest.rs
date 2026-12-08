use axum::Json;
use axum::Router;
use axum::body::Body as ResponseBody;
use axum::extract::{DefaultBodyLimit, Multipart, Path, State};
use axum::http::{HeaderValue, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde::Serialize;
use serde_json::json;
use tokio_util::io::ReaderStream;

use super::{FileEntity, MAX_BULK_FILES, MAX_FILE_SIZE, Upload};
use crate::app::AppState;
use crate::auth::AuthUser;
use crate::error::{AppError, AppResult, ErrorCode};
use crate::rest::ErrorBody;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/upload", post(upload_one))
        .route("/upload-many", post(upload_many))
        .layer(DefaultBodyLimit::max(
            MAX_FILE_SIZE * MAX_BULK_FILES + 1024 * 1024,
        ))
        .route("/download/{*path}", get(download))
}

/// The files under `file_field` plus the optional `folder` text field.
async fn read_form(
    mut form: Multipart,
    file_field: &str,
    max_files: usize,
) -> AppResult<(Vec<Upload>, String)> {
    let mut files = Vec::new();
    let mut folder = String::new();
    while let Some(field) = form.next_field().await.map_err(bad_form)? {
        let name = field.name().unwrap_or_default().to_owned();
        if name == "folder" {
            folder = field.text().await.map_err(bad_form)?;
        } else if name == file_field {
            if files.len() == max_files {
                return Err(AppError::bad_input("errors.too_many_files")
                    .arg("max", max_files)
                    .details(json!({ "maxFiles": max_files })));
            }
            let filename = field.file_name().unwrap_or("upload").to_owned();
            let mime_type = field
                .content_type()
                .unwrap_or("application/octet-stream")
                .to_owned();
            let bytes = field.bytes().await.map_err(bad_form)?;
            if bytes.len() > MAX_FILE_SIZE {
                return Err(super::file_too_large(&filename));
            }
            files.push(Upload {
                filename,
                mime_type,
                bytes,
            });
        }
    }
    Ok((files, folder))
}

fn bad_form(err: axum::extract::multipart::MultipartError) -> AppError {
    if err.status() == axum::http::StatusCode::PAYLOAD_TOO_LARGE {
        return AppError::new(ErrorCode::PayloadTooLarge)
            .message("errors.file_too_large")
            .arg("maxMb", MAX_FILE_SIZE / (1024 * 1024));
    }
    AppError::bad_input("errors.invalid_body").details(json!({ "reason": err.body_text() }))
}

fn file_required() -> AppError {
    AppError::bad_input("errors.file_required")
        .field("file", crate::error::Message::new("errors.file_required"))
}

#[derive(Serialize, utoipa::ToSchema)]
pub struct UploadedFile {
    data: FileEntity,
    #[schema(example = "File uploaded successfully")]
    message: String,
}

#[derive(Serialize, utoipa::ToSchema)]
pub struct UploadedFiles {
    data: Vec<FileEntity>,
    #[schema(example = "2 file(s) uploaded successfully")]
    message: String,
}

/// The multipart form for `/files/upload`.
#[derive(utoipa::ToSchema)]
#[allow(dead_code)]
struct UploadForm {
    #[schema(format = Binary, content_media_type = "application/octet-stream")]
    file: String,
    /// Optional subfolder under the uploads root.
    folder: Option<String>,
}

/// The multipart form for `/files/upload-many`.
#[derive(utoipa::ToSchema)]
#[allow(dead_code)]
struct UploadManyForm {
    /// Up to 10 files.
    #[schema(format = Binary, content_media_type = "application/octet-stream")]
    files: Vec<String>,
    folder: Option<String>,
}

/// Stores one file, at most 10 MB: JPEG, PNG, GIF, WebP, PDF, CSV, DOCX or XLSX.
#[utoipa::path(post, path = "/files/upload", tag = "files", security(("bearer" = [])),
    request_body(content = UploadForm, content_type = "multipart/form-data"),
    responses(
        (status = 200, body = UploadedFile),
        (status = 400, description = "No file, or a type that isn't allowed", body = ErrorBody),
        (status = 401, body = ErrorBody),
        (status = 413, description = "Larger than 10 MB", body = ErrorBody),
    ))]
async fn upload_one(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    form: Multipart,
) -> AppResult<Json<UploadedFile>> {
    let (files, folder) = read_form(form, "file", 1).await?;
    let file = files.into_iter().next().ok_or_else(file_required)?;
    let data = super::upload(&state, file, &folder, user.id).await?;
    Ok(Json(UploadedFile {
        data,
        message: "File uploaded successfully".into(),
    }))
}

/// Stores up to 10 files with the same rules as `/files/upload`.
#[utoipa::path(post, path = "/files/upload-many", tag = "files", security(("bearer" = [])),
    request_body(content = UploadManyForm, content_type = "multipart/form-data"),
    responses(
        (status = 200, body = UploadedFiles),
        (status = 400, description = "No files, too many, or a type that isn't allowed", body = ErrorBody),
        (status = 401, body = ErrorBody),
        (status = 413, description = "A file larger than 10 MB", body = ErrorBody),
    ))]
async fn upload_many(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    form: Multipart,
) -> AppResult<Json<UploadedFiles>> {
    let (files, folder) = read_form(form, "files", MAX_BULK_FILES).await?;
    if files.is_empty() {
        return Err(file_required());
    }
    let mut data = Vec::with_capacity(files.len());
    for file in files {
        data.push(super::upload(&state, file, &folder, user.id).await?);
    }
    let message = format!("{} file(s) uploaded successfully", data.len());
    Ok(Json(UploadedFiles { data, message }))
}

/// Streams a locally stored file with the type implied by our own stored
/// extension; anything not known to be safe inline is sent as an attachment.
#[utoipa::path(get, path = "/files/download/{path}", tag = "files", security(("bearer" = [])),
    params(("path" = String, Path, description = "The file's uri, as returned by an upload")),
    responses(
        (status = 200, description = "The file", content_type = "application/octet-stream"),
        (status = 401, body = ErrorBody),
        (status = 404, body = ErrorBody),
    ))]
async fn download(
    State(state): State<AppState>,
    AuthUser(_signed_in): AuthUser,
    Path(path): Path<String>,
) -> AppResult<Response> {
    let not_found = || AppError::not_found("File", &path).message("errors.record_not_found");
    let root_storage = state.storage.local_root().ok_or_else(not_found)?;
    let local = super::LocalStorage::new(root_storage);
    let file_path = local
        .resolve(&path.replace(',', "/"))
        .ok_or_else(|| AppError::bad_input("errors.invalid_path"))?;
    let file = tokio::fs::File::open(&file_path)
        .await
        .map_err(|_| not_found())?;

    let ext = file_path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| format!(".{e}"))
        .unwrap_or_default();
    let mime = super::mime_for_extension(&ext).unwrap_or("application/octet-stream");
    let disposition = if super::INLINE_MIME_TYPES.contains(&mime) {
        "inline".to_owned()
    } else {
        let name = file_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("download");
        format!("attachment; filename=\"{name}\"")
    };

    let mut response = ResponseBody::from_stream(ReaderStream::new(file)).into_response();
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(mime));
    if let Ok(value) = HeaderValue::from_str(&disposition) {
        headers.insert(header::CONTENT_DISPOSITION, value);
    }
    Ok(response)
}
