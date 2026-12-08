use sqlx::PgPool;

use crate::auth::secrets::hash_password;
use crate::common::{Timestamp, new_unique_id};
use crate::error::AppResult;
use crate::permissions::{ADMIN_ROLE_NAME, ALL_PERMISSIONS, DEFAULT_ROLE_NAME};

pub const DEMO_PASSWORD: &str = "Password123!";
pub const DEMO_ADMIN_EMAIL: &str = "admin@example.com";
pub const DEMO_USER_EMAIL: &str = "user@example.com";

/// "users.create" → "Create users"
pub fn describe_permission(name: &str) -> String {
    let (resource, verb) = name.split_once('.').unwrap_or((name, ""));
    let mut chars = verb.chars();
    let verb = chars
        .next()
        .map(|first| first.to_uppercase().chain(chars).collect::<String>())
        .unwrap_or_default();
    format!("{verb} {resource}")
}

/// Every permission, the USER and ADMIN roles (ADMIN holds every
/// permission), and, outside production, the two demo accounts. Safe to run
/// again: existing rows are left as they are.
pub async fn run(db: &PgPool, demo_users: bool) -> AppResult<()> {
    let now = Timestamp::now();
    let mut tx = db.begin().await?;

    for name in ALL_PERMISSIONS {
        sqlx::query(
            "INSERT INTO permissions (unique_id, name, description, updated_at) VALUES ($1, $2, $3, $4) \
             ON CONFLICT (name) DO NOTHING",
        )
        .bind(new_unique_id())
        .bind(name)
        .bind(describe_permission(name))
        .bind(now)
        .execute(&mut *tx)
        .await?;
    }
    for (name, description) in [
        (DEFAULT_ROLE_NAME, "Default role for new accounts"),
        (ADMIN_ROLE_NAME, "Full administrative access"),
    ] {
        sqlx::query(
            "INSERT INTO roles (unique_id, name, description, updated_at) VALUES ($1, $2, $3, $4) \
             ON CONFLICT (name) DO NOTHING",
        )
        .bind(new_unique_id())
        .bind(name)
        .bind(description)
        .bind(now)
        .execute(&mut *tx)
        .await?;
    }
    sqlx::query(
        r#"INSERT INTO "_RolePermissions" ("A", "B")
           SELECT p.id, r.id FROM permissions p, roles r WHERE r.name = $1 AND p.name = ANY($2)
           ON CONFLICT DO NOTHING"#,
    )
    .bind(ADMIN_ROLE_NAME)
    .bind(ALL_PERMISSIONS)
    .execute(&mut *tx)
    .await?;

    if demo_users {
        let hash = hash_password(DEMO_PASSWORD).await?;
        for (email, first_name, last_name, role) in [
            (DEMO_ADMIN_EMAIL, "Admin", "User", ADMIN_ROLE_NAME),
            (DEMO_USER_EMAIL, "Regular", "User", DEFAULT_ROLE_NAME),
        ] {
            sqlx::query(
                "INSERT INTO users (unique_id, email, password, first_name, last_name, role_id, \
                 email_verified_at, preferred_locale, updated_at) \
                 SELECT $1, $2, $3, $4, $5, r.id, $6, 'en', $6 FROM roles r WHERE r.name = $7 \
                 ON CONFLICT (email) DO NOTHING",
            )
            .bind(new_unique_id())
            .bind(email)
            .bind(&hash)
            .bind(first_name)
            .bind(last_name)
            .bind(now)
            .bind(role)
            .execute(&mut *tx)
            .await?;
        }
    }
    tx.commit().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn describes_permissions_like_the_nestjs_seed() {
        assert_eq!(describe_permission("users.create"), "Create users");
        assert_eq!(describe_permission("seo.manage"), "Manage seo");
    }
}
