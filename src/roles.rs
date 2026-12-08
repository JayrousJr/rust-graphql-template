use async_graphql::{ComplexObject, Context, Enum, InputObject, Object, SimpleObject};
use sqlx::AssertSqlSafe;
use sqlx::{FromRow, PgPool, Postgres, QueryBuilder};

use crate::common::{
    BaseFilter, DateRangeInput, Filter, OrderDirection, Page, Paginated, PaginationInput,
    Timestamp, new_unique_id, soft_delete,
};
use crate::error::{AppError, AppResult, Message, Validation};
use crate::graphql::{CtxExt, RolePermissions};
use crate::permissions::{PermissionEntity, keys, missing_permissions};
use crate::rate_limit::Tier;
use crate::{list_response, message_response, mutation_response};

#[derive(SimpleObject, FromRow, Debug, Clone, PartialEq, Eq)]
#[graphql(complex)]
pub struct RoleEntity {
    #[graphql(skip)]
    pub id: i32,
    pub unique_id: String,
    /// Role name, e.g. ADMIN
    pub name: String,
    /// Role description
    pub description: Option<String>,
    pub is_active: bool,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
}

#[ComplexObject]
impl RoleEntity {
    async fn permissions(&self, ctx: &Context<'_>) -> AppResult<Option<Vec<PermissionEntity>>> {
        Ok(Some(
            ctx.loader()
                .load_one(RolePermissions(self.id))
                .await?
                .unwrap_or_default(),
        ))
    }
}

pub const ROLE_COLUMNS: &str =
    "r.id, r.unique_id, r.name, r.description, r.is_active, r.created_at, r.updated_at";

list_response!(RoleListResponse, RoleEntity);
mutation_response!(RoleMutationResponse, RoleEntity);
message_response!(DeleteRoleResponse);

#[derive(Enum, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RoleOrderField {
    Name,
    #[default]
    CreatedAt,
}

#[derive(InputObject, Debug, Clone, Copy, Default)]
pub struct RoleOrderInput {
    #[graphql(default)]
    pub field: RoleOrderField,
    #[graphql(default)]
    pub direction: OrderDirection,
}

#[derive(InputObject, Debug, Clone, Default)]
pub struct RoleFilterInput {
    pub unique_id: Option<String>,
    pub is_active: Option<bool>,
    pub is_deleted: Option<bool>,
    pub created_at: Option<DateRangeInput>,
    pub updated_at: Option<DateRangeInput>,
    pub name: Option<String>,
}

#[derive(InputObject, Debug, Clone)]
pub struct CreateRoleInput {
    pub name: String,
    pub description: Option<String>,
    pub permission_names: Option<Vec<String>>,
}

#[derive(InputObject, Debug, Clone)]
pub struct UpdateRoleInput {
    pub unique_id: String,
    pub name: Option<String>,
    pub description: Option<String>,
    pub permission_names: Option<Vec<String>>,
}

pub async fn find_by_name(db: &PgPool, name: &str) -> AppResult<Option<RoleEntity>> {
    Ok(sqlx::query_as::<_, RoleEntity>(AssertSqlSafe(format!(
        "SELECT {ROLE_COLUMNS} FROM roles r WHERE r.name = $1 AND r.is_deleted = false"
    )))
    .bind(name)
    .fetch_optional(db)
    .await?)
}

/// The role, or a NOT_FOUND naming it.
pub async fn require_by_name(db: &PgPool, name: &str) -> AppResult<RoleEntity> {
    find_by_name(db, name).await?.ok_or_else(|| {
        AppError::not_found("Role", name)
            .message("errors.role_not_found")
            .arg("role", name)
            .field(
                "roleName",
                Message::new("errors.role_not_found").arg("role", name),
            )
    })
}

pub async fn find_by_unique_id(db: &PgPool, unique_id: &str) -> AppResult<RoleEntity> {
    sqlx::query_as::<_, RoleEntity>(AssertSqlSafe(format!(
        "SELECT {ROLE_COLUMNS} FROM roles r WHERE r.unique_id = $1 AND r.is_deleted = false"
    )))
    .bind(unique_id)
    .fetch_optional(db)
    .await?
    .ok_or_else(|| AppError::not_found("Role", unique_id))
}

/// Fails with every unknown permission listed, so all of them can be fixed at once.
pub async fn ensure_permissions_exist(db: &PgPool, field: &str, names: &[String]) -> AppResult<()> {
    let missing = missing_permissions(db, names).await?;
    if missing.is_empty() {
        return Ok(());
    }
    let list = missing.join(", ");
    Err(AppError::bad_input("errors.permissions_not_found")
        .arg("permissions", &list)
        .field(
            field,
            Message::new("errors.permissions_not_found").arg("permissions", &list),
        )
        .details(serde_json::json!({ "missing": missing })))
}

fn validate_names(field: &str, names: Option<&Vec<String>>, v: &mut Validation) {
    if let Some(names) = names {
        let unique: std::collections::HashSet<_> = names.iter().collect();
        v.check(field, unique.len() == names.len(), "arrayUnique");
    }
}

async fn set_role_permissions(
    tx: &mut sqlx::PgConnection,
    role_id: i32,
    names: &[String],
) -> AppResult<()> {
    sqlx::query(r#"DELETE FROM "_RolePermissions" WHERE "B" = $1"#)
        .bind(role_id)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        r#"INSERT INTO "_RolePermissions" ("A", "B")
           SELECT id, $1 FROM permissions WHERE name = ANY($2) AND is_deleted = false"#,
    )
    .bind(role_id)
    .bind(names)
    .execute(&mut *tx)
    .await?;
    Ok(())
}

fn push_where(qb: &mut QueryBuilder<Postgres>, filter: &RoleFilterInput) {
    Filter::audited(qb, "r")
        .base(&BaseFilter {
            unique_id: filter.unique_id.as_deref(),
            is_active: filter.is_active,
            is_deleted: filter.is_deleted,
            created_at: filter.created_at,
            updated_at: filter.updated_at,
        })
        .contains("name", filter.name.as_deref());
}

pub async fn list(
    db: &PgPool,
    filter: &RoleFilterInput,
    order: RoleOrderInput,
    page: Page,
) -> AppResult<Paginated<RoleEntity>> {
    let mut select = QueryBuilder::new(format!("SELECT {ROLE_COLUMNS} FROM roles r"));
    push_where(&mut select, filter);
    let column = match order.field {
        RoleOrderField::Name => "name",
        RoleOrderField::CreatedAt => "created_at",
    };
    let dir = order.direction.sql();
    select.push(format_args!(" ORDER BY r.{column} {dir}, r.id {dir}"));
    page.push_limit(&mut select);

    let mut count = QueryBuilder::new("SELECT count(*) FROM roles r");
    push_where(&mut count, filter);

    let (rows, total) = tokio::try_join!(
        select.build_query_as::<RoleEntity>().fetch_all(db),
        count.build_query_scalar::<i64>().fetch_one(db),
    )?;
    Ok(page.wrap(rows, total))
}

#[derive(Default)]
pub struct RolesQuery;

#[Object]
impl RolesQuery {
    async fn get_roles(
        &self,
        ctx: &Context<'_>,
        pagination: Option<PaginationInput>,
        filter: Option<RoleFilterInput>,
        order_by: Option<RoleOrderInput>,
    ) -> AppResult<RoleListResponse> {
        ctx.rate_limit(Tier::List, "getRoles", None).await?;
        ctx.require(keys::ROLES_READ, &[]).await?;
        let page = Page::from_input(pagination)?;
        let filter = filter.unwrap_or_default();
        Ok(
            list(&ctx.state().db, &filter, order_by.unwrap_or_default(), page)
                .await?
                .into(),
        )
    }
}

#[derive(Default)]
pub struct RolesMutation;

#[Object]
impl RolesMutation {
    async fn create_role(
        &self,
        ctx: &Context<'_>,
        create_role_input: CreateRoleInput,
    ) -> AppResult<RoleMutationResponse> {
        let actor = ctx.require(keys::ROLES_MANAGE, &[]).await?.id;
        let input = create_role_input;
        let mut v = Validation::new();
        v.check("name", !input.name.trim().is_empty(), "isNotEmpty");
        validate_names("permissionNames", input.permission_names.as_ref(), &mut v);
        v.finish()?;

        let db = &ctx.state().db;
        if let Some(names) = &input.permission_names {
            ensure_permissions_exist(db, "permissionNames", names).await?;
        }

        let mut tx = db.begin().await?;
        let id: i32 = sqlx::query_scalar(
            "INSERT INTO roles (unique_id, name, description, created_by_id, updated_at) \
             VALUES ($1, $2, $3, $4, $5) RETURNING id",
        )
        .bind(new_unique_id())
        .bind(input.name.trim())
        .bind(&input.description)
        .bind(actor)
        .bind(Timestamp::now())
        .fetch_one(&mut *tx)
        .await?;
        if let Some(names) = &input.permission_names {
            set_role_permissions(&mut tx, id, names).await?;
        }
        tx.commit().await?;

        let data = sqlx::query_as::<_, RoleEntity>(AssertSqlSafe(format!(
            "SELECT {ROLE_COLUMNS} FROM roles r WHERE r.id = $1"
        )))
        .bind(id)
        .fetch_one(db)
        .await?;
        Ok(RoleMutationResponse {
            message: ctx.t("success.ROLE_CREATE"),
            data,
        })
    }

    async fn update_role(
        &self,
        ctx: &Context<'_>,
        update_role_input: UpdateRoleInput,
    ) -> AppResult<RoleMutationResponse> {
        let actor = ctx.require(keys::ROLES_MANAGE, &[]).await?.id;
        let input = update_role_input;
        let mut v = Validation::new();
        if let Some(name) = &input.name {
            v.check("name", !name.trim().is_empty(), "isNotEmpty");
        }
        validate_names("permissionNames", input.permission_names.as_ref(), &mut v);
        v.finish()?;

        let state = ctx.state();
        let role = find_by_unique_id(&state.db, &input.unique_id).await?;
        if let Some(names) = &input.permission_names {
            ensure_permissions_exist(&state.db, "permissionNames", names).await?;
        }

        let mut tx = state.db.begin().await?;
        crate::common::Update::new("roles", Some(actor))
            .set_if("name", input.name.as_deref().map(str::trim))
            .set_if("description", input.description.as_deref())
            .by_id(&mut *tx, role.id)
            .await?;
        if let Some(names) = &input.permission_names {
            set_role_permissions(&mut tx, role.id, names).await?;
        }
        tx.commit().await?;
        if input.permission_names.is_some() {
            state.permissions.clear();
        }

        let data = find_by_unique_id(&state.db, &input.unique_id).await?;
        Ok(RoleMutationResponse {
            message: ctx.t("success.ROLE_UPDATE"),
            data,
        })
    }

    async fn delete_role(
        &self,
        ctx: &Context<'_>,
        unique_id: String,
    ) -> AppResult<DeleteRoleResponse> {
        let actor = ctx.require(keys::ROLES_MANAGE, &[]).await?.id;
        let state = ctx.state();
        if !soft_delete(&state.db, "roles", &unique_id, Some(actor)).await? {
            return Err(AppError::not_found("Role", &unique_id));
        }
        state.permissions.clear();
        Ok(DeleteRoleResponse {
            message: ctx.t("success.ROLE_DELETE"),
        })
    }
}
