use sqlx::AssertSqlSafe;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_graphql::{Context, Object, SimpleObject};
use sqlx::{FromRow, PgPool};

use crate::common::Timestamp;
use crate::error::AppResult;
use crate::graphql::CtxExt;
use crate::rate_limit::Tier;

/// Every permission key. Each is a `permissions.name` row (see the seeder) and
/// is referenced from resolvers, so a typo is a compile error.
pub mod keys {
    pub const USERS_CREATE: &str = "users.create";
    pub const USERS_READ: &str = "users.read";
    pub const USERS_UPDATE: &str = "users.update";
    pub const USERS_DELETE: &str = "users.delete";
    pub const ROLES_READ: &str = "roles.read";
    pub const ROLES_MANAGE: &str = "roles.manage";
    pub const PERMISSIONS_READ: &str = "permissions.read";
    pub const PERMISSIONS_MANAGE: &str = "permissions.manage";
    pub const CAMPAIGNS_READ: &str = "campaigns.read";
    pub const CAMPAIGNS_MANAGE: &str = "campaigns.manage";
    pub const NEWSLETTER_READ: &str = "newsletter.read";
    pub const FILES_READ: &str = "files.read";
    pub const FILES_DELETE: &str = "files.delete";
    pub const ANALYTICS_READ: &str = "analytics.read";
    pub const CONTENT_READ: &str = "content.read";
    pub const CONTENT_MANAGE: &str = "content.manage";
    pub const SEO_MANAGE: &str = "seo.manage";
}

pub const ALL_PERMISSIONS: &[&str] = &[
    keys::USERS_CREATE,
    keys::USERS_READ,
    keys::USERS_UPDATE,
    keys::USERS_DELETE,
    keys::ROLES_READ,
    keys::ROLES_MANAGE,
    keys::PERMISSIONS_READ,
    keys::PERMISSIONS_MANAGE,
    keys::CAMPAIGNS_READ,
    keys::CAMPAIGNS_MANAGE,
    keys::NEWSLETTER_READ,
    keys::FILES_READ,
    keys::FILES_DELETE,
    keys::ANALYTICS_READ,
    keys::CONTENT_READ,
    keys::CONTENT_MANAGE,
    keys::SEO_MANAGE,
];

/// Role assigned to new accounts.
pub const DEFAULT_ROLE_NAME: &str = "USER";
pub const ADMIN_ROLE_NAME: &str = "ADMIN";

#[derive(SimpleObject, FromRow, Debug, Clone, PartialEq, Eq)]
pub struct PermissionEntity {
    #[graphql(skip)]
    pub id: i32,
    pub unique_id: String,
    /// Permission key, e.g. users.delete
    pub name: String,
    /// Permission description
    pub description: Option<String>,
    pub is_active: bool,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
}

pub const PERMISSION_COLUMNS: &str =
    "p.id, p.unique_id, p.name, p.description, p.is_active, p.created_at, p.updated_at";

const CACHE_TTL: Duration = Duration::from_secs(60);

/// A user's effective permissions (their role's plus any granted directly),
/// cached for a minute. Every change to roles or grants invalidates the user.
#[derive(Clone, Default)]
pub struct PermissionCache(Arc<Mutex<CachedGrants>>);

/// user id → (when loaded, effective permission names)
type CachedGrants = HashMap<i32, (Instant, Arc<HashSet<String>>)>;

impl PermissionCache {
    pub async fn effective(&self, db: &PgPool, user_id: i32) -> AppResult<Arc<HashSet<String>>> {
        if let Some(cached) = self.fresh(user_id) {
            return Ok(cached);
        }

        let names: Vec<String> = sqlx::query_scalar(
            r#"SELECT p.name FROM permissions p
               JOIN "_RolePermissions" rp ON rp."A" = p.id
               JOIN users u ON u.role_id = rp."B"
               WHERE u.id = $1 AND p.is_deleted = false
               UNION
               SELECT p.name FROM permissions p
               JOIN "_UserPermissions" up ON up."A" = p.id
               WHERE up."B" = $1 AND p.is_deleted = false"#,
        )
        .bind(user_id)
        .fetch_all(db)
        .await?;

        let set = Arc::new(names.into_iter().collect::<HashSet<_>>());
        self.lock()
            .insert(user_id, (Instant::now(), Arc::clone(&set)));
        Ok(set)
    }

    pub fn invalidate(&self, user_id: i32) {
        self.lock().remove(&user_id);
    }

    /// After a role's permissions change, every holder of the role is stale.
    pub fn clear(&self) {
        self.lock().clear();
    }

    fn fresh(&self, user_id: i32) -> Option<Arc<HashSet<String>>> {
        let mut cache = self.lock();
        match cache.get(&user_id) {
            Some((at, set)) if at.elapsed() < CACHE_TTL => Some(Arc::clone(set)),
            Some(_) => {
                cache.remove(&user_id);
                None
            }
            None => None,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, CachedGrants> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// Names that are not active permissions, in the order given.
pub async fn missing_permissions(db: &PgPool, names: &[String]) -> AppResult<Vec<String>> {
    if names.is_empty() {
        return Ok(Vec::new());
    }
    let found: HashSet<String> = sqlx::query_scalar(
        "SELECT name FROM permissions WHERE name = ANY($1) AND is_deleted = false",
    )
    .bind(names)
    .fetch_all(db)
    .await?
    .into_iter()
    .collect();
    Ok(names
        .iter()
        .filter(|n| !found.contains(*n))
        .cloned()
        .collect())
}

#[derive(Default)]
pub struct PermissionsQuery;

#[Object]
impl PermissionsQuery {
    async fn get_all_permissions(&self, ctx: &Context<'_>) -> AppResult<Vec<PermissionEntity>> {
        ctx.rate_limit(Tier::List, "getAllPermissions", None)
            .await?;
        ctx.require(keys::PERMISSIONS_READ, &[]).await?;
        let rows = sqlx::query_as::<_, PermissionEntity>(AssertSqlSafe(format!(
            "SELECT {PERMISSION_COLUMNS} FROM permissions p WHERE p.is_deleted = false ORDER BY p.name"
        )))
        .fetch_all(&ctx.state().db)
        .await?;
        Ok(rows)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_key_is_listed_once() {
        let unique: HashSet<_> = ALL_PERMISSIONS.iter().collect();
        assert_eq!(unique.len(), ALL_PERMISSIONS.len());
        assert_eq!(ALL_PERMISSIONS.len(), 17);
    }

    #[test]
    fn cache_entries_can_be_invalidated() {
        let cache = PermissionCache::default();
        cache.lock().insert(
            1,
            (Instant::now(), Arc::new(HashSet::from(["a".to_owned()]))),
        );
        assert!(cache.fresh(1).is_some());
        cache.invalidate(1);
        assert!(cache.fresh(1).is_none());

        cache
            .lock()
            .insert(2, (Instant::now() - CACHE_TTL, Arc::new(HashSet::new())));
        assert!(cache.fresh(2).is_none(), "expired entries are dropped");
    }
}
