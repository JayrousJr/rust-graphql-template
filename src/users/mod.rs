pub mod repo;

use std::collections::HashSet;

use async_graphql::{ComplexObject, Context, Enum, InputObject, Object, SimpleObject};
use serde::Serialize;

use crate::common::{
    BaseFilter, DateRangeInput, OrderDirection, Page, PaginationInput, Timestamp, Update,
    soft_delete,
};
use crate::error::{AppError, AppResult, Message, Validation};
use crate::graphql::{CtxExt, FileById, RoleById, RolePermissions, UserPermissions};
use crate::permissions::{ADMIN_ROLE_NAME, DEFAULT_ROLE_NAME, PermissionEntity, keys};
use crate::rate_limit::Tier;
use crate::roles::{RoleEntity, ensure_permissions_exist, require_by_name};
use crate::storage::FileEntity;
use crate::validate;
use crate::{app::AppState, auth::secrets, list_response, message_response, mutation_response};

pub use repo::UserRow;

#[derive(SimpleObject, Serialize, Debug, Clone, PartialEq, Eq, utoipa::ToSchema)]
#[graphql(complex)]
#[serde(rename_all = "camelCase")]
pub struct UserEntity {
    #[graphql(skip)]
    #[serde(skip)]
    pub id: i32,
    #[graphql(skip)]
    #[serde(skip)]
    pub role_id: i32,
    #[graphql(skip)]
    #[serde(rename = "role")]
    pub role_name: String,
    #[graphql(skip)]
    #[serde(skip)]
    pub avatar_id: Option<i32>,
    pub unique_id: String,
    /// User Email
    pub email: String,
    /// First Name
    pub first_name: String,
    /// User Last Name
    pub last_name: String,
    /// TenantId for SaaS Platforms
    pub tenant_id: Option<String>,
    /// Preferred display language (BCP 47 locale tag)
    pub preferred_locale: String,
    /// When the user verified their email address
    pub email_verified_at: Option<Timestamp>,
    pub is_active: bool,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
}

impl From<UserRow> for UserEntity {
    fn from(row: UserRow) -> Self {
        Self {
            id: row.id,
            role_id: row.role_id,
            role_name: row.role_name,
            avatar_id: row.avatar_id,
            unique_id: row.unique_id,
            email: row.email,
            first_name: row.first_name,
            last_name: row.last_name,
            tenant_id: row.tenant_id,
            preferred_locale: row.preferred_locale,
            email_verified_at: row.email_verified_at,
            is_active: row.is_active,
            created_at: row.created_at,
            updated_at: row.updated_at,
        }
    }
}

#[ComplexObject]
impl UserEntity {
    /// User Role
    async fn role(&self, ctx: &Context<'_>) -> AppResult<RoleEntity> {
        ctx.loader()
            .load_one(RoleById(self.role_id))
            .await?
            .ok_or_else(|| AppError::not_found("Role", self.role_id))
    }

    /// Direct permissions granted to this user
    async fn permissions(&self, ctx: &Context<'_>) -> AppResult<Option<Vec<PermissionEntity>>> {
        Ok(ctx.loader().load_one(UserPermissions(self.id)).await?)
    }

    /// All permissions: role permissions + direct user permissions (deduplicated)
    async fn all_permissions(&self, ctx: &Context<'_>) -> AppResult<Option<Vec<PermissionEntity>>> {
        let loader = ctx.loader();
        let (from_role, direct) = tokio::try_join!(
            loader.load_one(RolePermissions(self.role_id)),
            loader.load_one(UserPermissions(self.id)),
        )?;
        let mut seen = HashSet::new();
        Ok(Some(
            from_role
                .into_iter()
                .flatten()
                .chain(direct.into_iter().flatten())
                .filter(|p| seen.insert(p.name.clone()))
                .collect(),
        ))
    }

    async fn avatar(&self, ctx: &Context<'_>) -> AppResult<Option<FileEntity>> {
        match self.avatar_id {
            Some(id) => Ok(ctx.loader().load_one(FileById(id)).await?),
            None => Ok(None),
        }
    }
}

list_response!(UserListResponse, UserEntity);
mutation_response!(UserMutationResponse, UserEntity);
message_response!(DeleteUserResponse);

#[derive(Enum, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UserOrderField {
    FirstName,
    LastName,
    Email,
    #[default]
    CreatedAt,
}

impl UserOrderField {
    pub fn column(self) -> &'static str {
        match self {
            Self::FirstName => "first_name",
            Self::LastName => "last_name",
            Self::Email => "email",
            Self::CreatedAt => "created_at",
        }
    }
}

#[derive(InputObject, Debug, Clone, Copy, Default)]
pub struct UserOrderInput {
    #[graphql(default)]
    pub field: UserOrderField,
    #[graphql(default)]
    pub direction: OrderDirection,
}

#[derive(InputObject, Debug, Clone, Default)]
pub struct UserFilterInput {
    pub unique_id: Option<String>,
    pub is_active: Option<bool>,
    pub is_deleted: Option<bool>,
    pub created_at: Option<DateRangeInput>,
    pub updated_at: Option<DateRangeInput>,
    pub email: Option<String>,
    pub first_name: Option<String>,
    pub last_name: Option<String>,
    pub role: Option<String>,
}

impl UserFilterInput {
    pub fn base(&self) -> BaseFilter<'_> {
        BaseFilter {
            unique_id: self.unique_id.as_deref(),
            is_active: self.is_active,
            is_deleted: self.is_deleted,
            created_at: self.created_at,
            updated_at: self.updated_at,
        }
    }
}

#[derive(InputObject, Debug, Clone)]
pub struct CreateUserInput {
    pub email: String,
    pub password: String,
    pub first_name: String,
    pub last_name: String,
    /// Role to assign. Defaults to the standard user role.
    pub role_name: Option<String>,
    /// Direct permissions to grant in addition to the role.
    pub permission_names: Option<Vec<String>>,
}

#[derive(InputObject, Debug, Clone)]
pub struct UpdateUserInput {
    pub unique_id: String,
    pub email: Option<String>,
    pub password: Option<String>,
    pub first_name: Option<String>,
    pub last_name: Option<String>,
    /// Role to assign. Defaults to the standard user role.
    pub role_name: Option<String>,
    /// Direct permissions to grant in addition to the role.
    pub permission_names: Option<Vec<String>>,
    /// BCP 47 locale tag (e.g. en, sw, fr)
    pub preferred_locale: Option<String>,
    /// UniqueId of an uploaded file to set as avatar
    pub avatar_unique_id: Option<String>,
}

#[derive(InputObject, Debug, Clone)]
pub struct AssignUserRoleInput {
    pub user_unique_id: String,
    pub role_name: String,
}

#[derive(InputObject, Debug, Clone)]
pub struct SetUserPermissionsInput {
    pub user_unique_id: String,
    pub permission_names: Vec<String>,
}

pub async fn load(state: &AppState, id: i32) -> AppResult<UserEntity> {
    Ok(repo::find_by_id(&state.db, id).await?.into())
}

fn check_unique(v: &mut Validation, field: &str, names: Option<&Vec<String>>) {
    if let Some(names) = names {
        let unique: HashSet<_> = names.iter().collect();
        v.check(field, unique.len() == names.len(), "arrayUnique");
    }
}

pub async fn create_user(
    state: &AppState,
    actor: i32,
    input: CreateUserInput,
) -> AppResult<UserEntity> {
    let mut v = Validation::new();
    v.check("email", validate::is_email(&input.email), "isEmail");
    validate::min_length(&mut v, "password", &input.password, 8);
    check_unique(&mut v, "permissionNames", input.permission_names.as_ref());
    v.finish()?;

    let db = &state.db;
    if repo::find_by_email(db, &input.email).await?.is_some() {
        return Err(email_in_use());
    }
    let role = require_by_name(db, input.role_name.as_deref().unwrap_or(DEFAULT_ROLE_NAME)).await?;
    if let Some(names) = &input.permission_names {
        ensure_permissions_exist(db, "permissionNames", names).await?;
    }

    let hash = secrets::hash_password(&input.password).await?;
    let mut tx = db.begin().await?;
    let id = repo::insert(
        &mut *tx,
        repo::NewUser {
            email: input.email.trim(),
            password_hash: &hash,
            first_name: &input.first_name,
            last_name: &input.last_name,
            role_id: role.id,
            is_active: true,
            email_verified_at: Some(Timestamp::now()),
            verification_token: None,
            verification_expires_at: None,
            created_by: Some(actor),
        },
    )
    .await?;
    if let Some(names) = &input.permission_names {
        repo::set_permissions(&mut tx, id, names).await?;
    }
    tx.commit().await?;
    state.permissions.invalidate(id);
    load(state, id).await
}

pub fn email_in_use() -> AppError {
    AppError::conflict("errors.email_in_use").field("email", Message::new("errors.email_in_use"))
}

pub async fn update_user(
    state: &AppState,
    actor: i32,
    input: UpdateUserInput,
) -> AppResult<UserEntity> {
    let mut v = Validation::new();
    if let Some(email) = &input.email {
        v.check("email", validate::is_email(email), "isEmail");
    }
    if let Some(password) = &input.password {
        validate::min_length(&mut v, "password", password, 8);
    }
    if let Some(locale) = &input.preferred_locale {
        v.check("preferredLocale", validate::is_locale(locale), "isLocale");
    }
    check_unique(&mut v, "permissionNames", input.permission_names.as_ref());
    v.finish()?;

    let db = &state.db;
    let user = repo::require_by_unique_id(db, &input.unique_id).await?;
    let role = match &input.role_name {
        Some(name) => Some(require_by_name(db, name).await?),
        None => None,
    };
    if let Some(names) = &input.permission_names {
        ensure_permissions_exist(db, "permissionNames", names).await?;
    }
    let avatar = match &input.avatar_unique_id {
        Some(unique_id) => Some(crate::storage::find(db, unique_id).await?.ok_or_else(|| {
            AppError::not_found("File", unique_id)
                .field("avatarUniqueId", Message::new("errors.record_not_found"))
        })?),
        None => None,
    };
    let password = match &input.password {
        Some(password) => Some(secrets::hash_password(password).await?),
        None => None,
    };

    let mut tx = db.begin().await?;
    Update::new("users", Some(actor))
        .set_if("email", input.email.as_deref().map(str::trim))
        .set_if("password", password)
        .set_if("first_name", input.first_name.as_deref())
        .set_if("last_name", input.last_name.as_deref())
        .set_if("preferred_locale", input.preferred_locale.as_deref())
        .set_if("role_id", role.as_ref().map(|r| r.id))
        .set_if("avatar_id", avatar.as_ref().map(|f| f.id))
        .by_id(&mut *tx, user.id)
        .await?;
    if let Some(names) = &input.permission_names {
        repo::set_permissions(&mut tx, user.id, names).await?;
    }
    tx.commit().await?;

    if let (Some(new), Some(old)) = (&avatar, user.avatar_id)
        && new.id != old
    {
        crate::storage::delete_by_id(state, old, Some(actor)).await?;
    }
    if role.is_some() || input.permission_names.is_some() {
        state.permissions.invalidate(user.id);
    }
    load(state, user.id).await
}

#[derive(Default)]
pub struct UsersQuery;

#[Object]
impl UsersQuery {
    async fn me(&self, ctx: &Context<'_>) -> AppResult<UserEntity> {
        let user = ctx.user()?;
        load(ctx.state(), user.id).await
    }

    async fn get_users(
        &self,
        ctx: &Context<'_>,
        pagination: Option<PaginationInput>,
        filter: Option<UserFilterInput>,
        order_by: Option<UserOrderInput>,
    ) -> AppResult<UserListResponse> {
        ctx.rate_limit(Tier::List, "getUsers", None).await?;
        ctx.require(keys::USERS_READ, &[]).await?;
        let page = Page::from_input(pagination)?;
        let filter = filter.unwrap_or_default();
        let rows = repo::list(&ctx.state().db, &filter, order_by.unwrap_or_default(), page).await?;
        Ok(rows.map(UserEntity::from).into())
    }
}

#[derive(Default)]
pub struct UsersMutation;

#[Object]
impl UsersMutation {
    async fn create_user(
        &self,
        ctx: &Context<'_>,
        create_user_input: CreateUserInput,
    ) -> AppResult<UserMutationResponse> {
        let actor = ctx
            .require(keys::USERS_CREATE, &[ADMIN_ROLE_NAME])
            .await?
            .id;
        let data = create_user(ctx.state(), actor, create_user_input).await?;
        Ok(UserMutationResponse {
            message: ctx.t("success.CREATE_USER"),
            data,
        })
    }

    async fn update_user(
        &self,
        ctx: &Context<'_>,
        update_user_input: UpdateUserInput,
    ) -> AppResult<UserMutationResponse> {
        let actor = ctx.require(keys::USERS_UPDATE, &[]).await?.id;
        let data = update_user(ctx.state(), actor, update_user_input).await?;
        Ok(UserMutationResponse {
            message: ctx.t("success.UPDATE_USER"),
            data,
        })
    }

    async fn delete_user(
        &self,
        ctx: &Context<'_>,
        unique_id: String,
    ) -> AppResult<DeleteUserResponse> {
        let actor = ctx.require(keys::USERS_DELETE, &[]).await?.id;
        if !soft_delete(&ctx.state().db, "users", &unique_id, Some(actor)).await? {
            return Err(AppError::not_found("User", &unique_id));
        }
        Ok(DeleteUserResponse {
            message: ctx.t("success.DELETE_USER"),
        })
    }

    async fn assign_user_role(
        &self,
        ctx: &Context<'_>,
        assign_user_role_input: AssignUserRoleInput,
    ) -> AppResult<UserMutationResponse> {
        let actor = ctx
            .require(keys::ROLES_MANAGE, &[ADMIN_ROLE_NAME])
            .await?
            .id;
        let input = assign_user_role_input;
        let state = ctx.state();
        let role = require_by_name(&state.db, &input.role_name).await?;
        let user = repo::require_by_unique_id(&state.db, &input.user_unique_id).await?;
        Update::new("users", Some(actor))
            .set("role_id", role.id)
            .by_id(&state.db, user.id)
            .await?;
        state.permissions.invalidate(user.id);
        Ok(UserMutationResponse {
            message: ctx.t("success.ROLE_ASSIGN"),
            data: load(state, user.id).await?,
        })
    }

    async fn set_user_permissions(
        &self,
        ctx: &Context<'_>,
        set_user_permissions_input: SetUserPermissionsInput,
    ) -> AppResult<UserMutationResponse> {
        let actor = ctx
            .require(keys::PERMISSIONS_MANAGE, &[ADMIN_ROLE_NAME])
            .await?
            .id;
        let input = set_user_permissions_input;
        let mut v = Validation::new();
        check_unique(&mut v, "permissionNames", Some(&input.permission_names));
        v.finish()?;

        let state = ctx.state();
        ensure_permissions_exist(&state.db, "permissionNames", &input.permission_names).await?;
        let user = repo::require_by_unique_id(&state.db, &input.user_unique_id).await?;
        let mut tx = state.db.begin().await?;
        repo::set_permissions(&mut tx, user.id, &input.permission_names).await?;
        Update::new("users", Some(actor))
            .by_id(&mut *tx, user.id)
            .await?;
        tx.commit().await?;
        state.permissions.invalidate(user.id);
        Ok(UserMutationResponse {
            message: ctx.t("success.PERMISSION_UPDATE"),
            data: load(state, user.id).await?,
        })
    }
}
