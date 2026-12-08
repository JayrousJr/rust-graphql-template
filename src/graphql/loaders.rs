use sqlx::AssertSqlSafe;
use std::collections::HashMap;
use std::sync::Arc;

use async_graphql::dataloader::Loader;
use sqlx::PgPool;

use crate::error::AppError;
use crate::permissions::{PERMISSION_COLUMNS, PermissionEntity};
use crate::roles::{ROLE_COLUMNS, RoleEntity};
use crate::storage::{FILE_COLUMNS, FileEntity};

/// Batches the lookups nested fields need, so a page of users costs one query
/// per relation instead of one per user.
pub struct DbLoader {
    db: PgPool,
}

impl DbLoader {
    pub fn new(db: PgPool) -> Self {
        Self { db }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RoleById(pub i32);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FileById(pub i32);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RolePermissions(pub i32);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct UserPermissions(pub i32);

type LoadError = Arc<AppError>;

fn ids<K: Copy>(keys: &[K], id: impl Fn(K) -> i32) -> Vec<i32> {
    keys.iter().map(|k| id(*k)).collect()
}

impl Loader<RoleById> for DbLoader {
    type Value = RoleEntity;
    type Error = LoadError;

    async fn load(&self, keys: &[RoleById]) -> Result<HashMap<RoleById, RoleEntity>, LoadError> {
        let rows = sqlx::query_as::<_, RoleEntity>(AssertSqlSafe(format!(
            "SELECT {ROLE_COLUMNS} FROM roles r WHERE r.id = ANY($1)"
        )))
        .bind(ids(keys, |k| k.0))
        .fetch_all(&self.db)
        .await
        .map_err(|e| Arc::new(AppError::from(e)))?;
        Ok(rows.into_iter().map(|r| (RoleById(r.id), r)).collect())
    }
}

impl Loader<FileById> for DbLoader {
    type Value = FileEntity;
    type Error = LoadError;

    async fn load(&self, keys: &[FileById]) -> Result<HashMap<FileById, FileEntity>, LoadError> {
        let rows = sqlx::query_as::<_, FileEntity>(AssertSqlSafe(format!(
            "SELECT {FILE_COLUMNS} FROM files f WHERE f.id = ANY($1) AND f.is_deleted = false"
        )))
        .bind(ids(keys, |k| k.0))
        .fetch_all(&self.db)
        .await
        .map_err(|e| Arc::new(AppError::from(e)))?;
        Ok(rows.into_iter().map(|f| (FileById(f.id), f)).collect())
    }
}

#[derive(sqlx::FromRow)]
struct OwnedPermission {
    owner_id: i32,
    #[sqlx(flatten)]
    permission: PermissionEntity,
}

async fn permissions_by_owner(
    db: &PgPool,
    join_table: &str,
    owners: Vec<i32>,
) -> Result<HashMap<i32, Vec<PermissionEntity>>, LoadError> {
    let rows = sqlx::query_as::<_, OwnedPermission>(AssertSqlSafe(format!(
        r#"SELECT j."B" AS owner_id, {PERMISSION_COLUMNS}
           FROM "{join_table}" j JOIN permissions p ON p.id = j."A"
           WHERE j."B" = ANY($1) AND p.is_deleted = false
           ORDER BY p.id"#
    )))
    .bind(&owners)
    .fetch_all(db)
    .await
    .map_err(|e| Arc::new(AppError::from(e)))?;

    let mut grouped: HashMap<i32, Vec<PermissionEntity>> =
        owners.into_iter().map(|id| (id, Vec::new())).collect();
    for row in rows {
        grouped
            .entry(row.owner_id)
            .or_default()
            .push(row.permission);
    }
    Ok(grouped)
}

impl Loader<RolePermissions> for DbLoader {
    type Value = Vec<PermissionEntity>;
    type Error = LoadError;

    async fn load(
        &self,
        keys: &[RolePermissions],
    ) -> Result<HashMap<RolePermissions, Vec<PermissionEntity>>, LoadError> {
        let grouped =
            permissions_by_owner(&self.db, "_RolePermissions", ids(keys, |k| k.0)).await?;
        Ok(grouped
            .into_iter()
            .map(|(id, perms)| (RolePermissions(id), perms))
            .collect())
    }
}

impl Loader<UserPermissions> for DbLoader {
    type Value = Vec<PermissionEntity>;
    type Error = LoadError;

    async fn load(
        &self,
        keys: &[UserPermissions],
    ) -> Result<HashMap<UserPermissions, Vec<PermissionEntity>>, LoadError> {
        let grouped =
            permissions_by_owner(&self.db, "_UserPermissions", ids(keys, |k| k.0)).await?;
        Ok(grouped
            .into_iter()
            .map(|(id, perms)| (UserPermissions(id), perms))
            .collect())
    }
}
