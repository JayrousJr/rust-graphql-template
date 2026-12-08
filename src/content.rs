use sqlx::AssertSqlSafe;
use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use async_graphql::{Context, Enum, InputObject, Object, SimpleObject};
use sqlx::{FromRow, PgPool, Postgres, QueryBuilder};
use unicode_normalization::UnicodeNormalization;

use crate::app::AppState;
use crate::common::{
    Page, Paginated, PaginationInput, Timestamp, Update, like_pattern, new_unique_id, soft_delete,
};
use crate::error::{AppError, AppResult, Message, Validation};
use crate::graphql::CtxExt;
use crate::permissions::keys;
use crate::rate_limit::Tier;
use crate::{list_response, message_response, mutation_response};

pub const DEFAULT_LOCALE: &str = "en";
const MAX_SLUG_LENGTH: usize = 80;
const MAX_META_TITLE: usize = 70;
const MAX_META_DESCRIPTION: usize = 160;

#[derive(Enum, sqlx::Type, Debug, Clone, Copy, PartialEq, Eq)]
#[sqlx(type_name = "TEXT", rename_all = "SCREAMING_SNAKE_CASE")]
pub enum PostStatus {
    Draft,
    Published,
    Archived,
}

impl PostStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Draft => "DRAFT",
            Self::Published => "PUBLISHED",
            Self::Archived => "ARCHIVED",
        }
    }
}

#[derive(SimpleObject, FromRow, Debug, Clone, PartialEq, Eq)]
pub struct PostEntity {
    #[graphql(skip)]
    pub id: i32,
    pub unique_id: String,
    pub slug: String,
    pub title: String,
    pub excerpt: Option<String>,
    pub body_html: String,
    pub status: PostStatus,
    pub locale: String,
    /// Shared by translations of the same article (hreflang groups)
    pub translation_key: String,
    pub published_at: Option<Timestamp>,
    pub meta_title: Option<String>,
    pub meta_description: Option<String>,
    pub canonical_url: Option<String>,
    pub no_index: bool,
    /// Cover image URI, resolved from the linked file
    pub cover_image: Option<String>,
    pub is_active: bool,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
}

const COLUMNS: &str = "p.id, p.unique_id, p.slug, p.title, p.excerpt, p.body_html, p.status::text AS status, \
     p.locale, p.translation_key, p.published_at, p.meta_title, p.meta_description, p.canonical_url, \
     p.no_index, f.uri AS cover_image, p.is_active, p.created_at, p.updated_at";
const FROM: &str = "posts p LEFT JOIN files f ON f.id = p.cover_image_id AND f.is_deleted = false";

list_response!(PostListResponse, PostEntity);
mutation_response!(PostMutationResponse, PostEntity);
message_response!(DeletePostResponse);

#[derive(InputObject, Debug, Clone, Default)]
pub struct PostFilterInput {
    pub search: Option<String>,
    pub status: Option<PostStatus>,
    pub locale: Option<String>,
}

#[derive(InputObject, Debug, Clone, Default)]
pub struct CreatePostInput {
    pub title: String,
    /// Derived from the title when omitted.
    pub slug: Option<String>,
    pub excerpt: Option<String>,
    pub body_html: String,
    pub locale: Option<String>,
    /// Links this post as a translation of an existing one.
    pub translation_key: Option<String>,
    pub status: Option<PostStatus>,
    pub meta_title: Option<String>,
    pub meta_description: Option<String>,
    pub canonical_url: Option<String>,
    pub no_index: Option<bool>,
    pub cover_image_unique_id: Option<String>,
    pub published_at: Option<Timestamp>,
}

#[derive(InputObject, Debug, Clone, Default)]
pub struct UpdatePostInput {
    pub unique_id: String,
    pub title: Option<String>,
    pub slug: Option<String>,
    pub excerpt: Option<String>,
    pub body_html: Option<String>,
    pub locale: Option<String>,
    pub translation_key: Option<String>,
    pub status: Option<PostStatus>,
    pub meta_title: Option<String>,
    pub meta_description: Option<String>,
    pub canonical_url: Option<String>,
    pub no_index: Option<bool>,
    pub cover_image_unique_id: Option<String>,
    pub published_at: Option<Timestamp>,
}

/// Post bodies are author-written HTML: only what we would render is stored.
/// The same allowlist as the NestJS sanitize-html options.
static SANITIZER: LazyLock<ammonia::Builder<'static>> = LazyLock::new(|| {
    let tags: HashSet<&str> = [
        "address",
        "article",
        "aside",
        "footer",
        "header",
        "h1",
        "h2",
        "h3",
        "h4",
        "h5",
        "h6",
        "hgroup",
        "main",
        "nav",
        "section",
        "blockquote",
        "dd",
        "div",
        "dl",
        "dt",
        "figcaption",
        "figure",
        "hr",
        "li",
        "ol",
        "p",
        "pre",
        "ul",
        "a",
        "abbr",
        "b",
        "bdi",
        "bdo",
        "br",
        "cite",
        "code",
        "data",
        "dfn",
        "em",
        "i",
        "kbd",
        "mark",
        "q",
        "rb",
        "rp",
        "rt",
        "rtc",
        "ruby",
        "s",
        "samp",
        "small",
        "span",
        "strong",
        "sub",
        "sup",
        "time",
        "u",
        "var",
        "wbr",
        "caption",
        "col",
        "colgroup",
        "table",
        "tbody",
        "td",
        "tfoot",
        "th",
        "thead",
        "tr",
        "img",
    ]
    .into();
    let attributes: HashMap<&str, HashSet<&str>> = [
        ("a", ["href", "name", "target", "rel"].into()),
        (
            "img",
            ["src", "alt", "title", "width", "height", "loading"].into(),
        ),
    ]
    .into();
    let mut builder = ammonia::Builder::empty();
    builder
        .tags(tags)
        .tag_attributes(attributes)
        .url_schemes(["http", "https", "mailto"].into())
        .clean_content_tags(["script", "style", "textarea", "option", "noscript"].into())
        .link_rel(None);
    builder
});

pub fn sanitize(html: &str) -> String {
    SANITIZER.clean(html).to_string()
}

/// Lowercase ASCII words joined by hyphens, accents dropped: "Café au lait!" → "cafe-au-lait".
pub fn slugify(value: &str) -> String {
    let mut slug = String::with_capacity(value.len());
    let mut pending_dash = false;
    for c in value.to_lowercase().nfd() {
        if ('\u{0300}'..='\u{036f}').contains(&c) {
            continue;
        }
        if c.is_ascii_alphanumeric() {
            if pending_dash && !slug.is_empty() {
                slug.push('-');
            }
            pending_dash = false;
            slug.push(c);
        } else {
            pending_dash = true;
        }
    }
    slug.truncate(MAX_SLUG_LENGTH);
    slug
}

fn validate_meta(meta_title: Option<&str>, meta_description: Option<&str>) -> AppResult<()> {
    let mut v = Validation::new();
    if let Some(title) = meta_title {
        crate::validate::max_length(&mut v, "metaTitle", Some(title), MAX_META_TITLE);
    }
    if let Some(description) = meta_description {
        crate::validate::max_length(
            &mut v,
            "metaDescription",
            Some(description),
            MAX_META_DESCRIPTION,
        );
    }
    v.finish()
}

pub async fn find(db: &PgPool, unique_id: &str) -> AppResult<PostEntity> {
    sqlx::query_as::<_, PostEntity>(AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM {FROM} WHERE p.unique_id = $1 AND p.is_deleted = false"
    )))
    .bind(unique_id)
    .fetch_optional(db)
    .await?
    .ok_or_else(|| AppError::not_found("Post", unique_id))
}

pub async fn find_published_by_slug(
    db: &PgPool,
    slug: &str,
    locale: &str,
) -> AppResult<PostEntity> {
    sqlx::query_as::<_, PostEntity>(AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM {FROM} WHERE p.slug = $1 AND p.locale = $2 \
         AND p.status = 'PUBLISHED' AND p.is_deleted = false"
    )))
    .bind(slug)
    .bind(locale)
    .fetch_optional(db)
    .await?
    .ok_or_else(|| {
        AppError::new(crate::error::ErrorCode::NotFound)
            .message("errors.record_not_found")
            .details(serde_json::json!({ "resource": "Post", "slug": slug, "locale": locale }))
    })
}

/// Appends -2, -3 … until the slug is free for that locale. Deleted posts
/// still hold their slug until they are purged, so they count as taken.
async fn unique_slug(
    db: &PgPool,
    base: &str,
    locale: &str,
    except: Option<i32>,
) -> AppResult<String> {
    let root = slugify(base);
    if root.is_empty() {
        return Err(AppError::bad_input("errors.invalid_slug")
            .field("slug", Message::new("errors.invalid_slug"))
            .details(serde_json::json!({ "given": base })));
    }
    let taken: HashSet<String> = sqlx::query_scalar(
        "SELECT slug FROM posts WHERE locale = $1 AND (slug = $2 OR slug LIKE $3) AND id IS DISTINCT FROM $4",
    )
    .bind(locale)
    .bind(&root)
    .bind(format!("{root}-%"))
    .bind(except)
    .fetch_all(db)
    .await?
    .into_iter()
    .collect();
    let mut candidate = root.clone();
    let mut suffix = 2;
    while taken.contains(&candidate) {
        candidate = format!("{root}-{suffix}");
        suffix += 1;
    }
    Ok(candidate)
}

async fn cover_image_id(db: &PgPool, unique_id: Option<&str>) -> AppResult<Option<i32>> {
    let Some(unique_id) = unique_id else {
        return Ok(None);
    };
    let file = crate::storage::find(db, unique_id).await?.ok_or_else(|| {
        AppError::not_found("File", unique_id).field(
            "coverImageUniqueId",
            Message::new("errors.record_not_found"),
        )
    })?;
    Ok(Some(file.id))
}

pub async fn create(state: &AppState, input: CreatePostInput, actor: i32) -> AppResult<PostEntity> {
    validate_meta(
        input.meta_title.as_deref(),
        input.meta_description.as_deref(),
    )?;
    let db = &state.db;
    let locale = input.locale.unwrap_or_else(|| DEFAULT_LOCALE.to_owned());
    let base = input
        .slug
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or(&input.title);
    let slug = unique_slug(db, base, &locale, None).await?;
    let cover = cover_image_id(db, input.cover_image_unique_id.as_deref()).await?;
    let status = input.status.unwrap_or(PostStatus::Draft);
    let published_at = input
        .published_at
        .or_else(|| (status == PostStatus::Published).then(Timestamp::now));

    let id: i32 = sqlx::query_scalar(
        "INSERT INTO posts (unique_id, slug, title, excerpt, body_html, status, locale, translation_key, \
         published_at, meta_title, meta_description, canonical_url, no_index, cover_image_id, author_id, \
         created_by_id, updated_at) \
         VALUES ($1, $2, $3, $4, $5, $6::\"PostStatus\", $7, $8, $9, $10, $11, $12, $13, $14, $15, $15, $16) RETURNING id",
    )
    .bind(new_unique_id())
    .bind(&slug)
    .bind(&input.title)
    .bind(&input.excerpt)
    .bind(sanitize(&input.body_html))
    .bind(status)
    .bind(&locale)
    .bind(input.translation_key.unwrap_or_else(new_unique_id))
    .bind(published_at)
    .bind(&input.meta_title)
    .bind(&input.meta_description)
    .bind(&input.canonical_url)
    .bind(input.no_index.unwrap_or(false))
    .bind(cover)
    .bind(actor)
    .bind(Timestamp::now())
    .fetch_one(db)
    .await?;
    find_by_id(db, id).await
}

async fn find_by_id(db: &PgPool, id: i32) -> AppResult<PostEntity> {
    Ok(sqlx::query_as::<_, PostEntity>(AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM {FROM} WHERE p.id = $1"
    )))
    .bind(id)
    .fetch_one(db)
    .await?)
}

pub async fn update(state: &AppState, input: UpdatePostInput, actor: i32) -> AppResult<PostEntity> {
    validate_meta(
        input.meta_title.as_deref(),
        input.meta_description.as_deref(),
    )?;
    let db = &state.db;
    let existing = find(db, &input.unique_id).await?;
    let locale = input
        .locale
        .clone()
        .unwrap_or_else(|| existing.locale.clone());

    let mut slug = existing.slug.clone();
    if let Some(wanted) = input.slug.as_deref().filter(|s| !s.is_empty())
        && slugify(wanted) != existing.slug
    {
        slug = unique_slug(db, wanted, &locale, Some(existing.id)).await?;
    }
    let cover = cover_image_id(db, input.cover_image_unique_id.as_deref()).await?;
    let becoming_published =
        input.status == Some(PostStatus::Published) && existing.status != PostStatus::Published;
    let published_at = input
        .published_at
        .or_else(|| becoming_published.then(Timestamp::now));

    let mut tx = db.begin().await?;
    if slug != existing.slug {
        crate::seo::moved(
            &mut tx,
            &format!("/blog/{}", existing.slug),
            &format!("/blog/{slug}"),
            actor,
        )
        .await?;
    }
    let mut update = Update::new("posts", Some(actor))
        .set("slug", slug)
        .set("locale", locale)
        .set_if("title", input.title.filter(|t| !t.is_empty()))
        .set_if("excerpt", input.excerpt)
        .set_if(
            "body_html",
            input
                .body_html
                .filter(|b| !b.is_empty())
                .map(|b| sanitize(&b)),
        )
        .set_if("translation_key", input.translation_key)
        .set_if("meta_title", input.meta_title)
        .set_if("meta_description", input.meta_description)
        .set_if("canonical_url", input.canonical_url)
        .set_if("no_index", input.no_index)
        .set_if("cover_image_id", cover)
        .set_if("published_at", published_at);
    if let Some(status) = input.status {
        update = update.set_raw(&format!("status = '{}'", status.as_str()));
    }
    update.by_id(&mut *tx, existing.id).await?;
    tx.commit().await?;
    find_by_id(db, existing.id).await
}

pub async fn delete(state: &AppState, unique_id: &str, actor: i32) -> AppResult<()> {
    if soft_delete(&state.db, "posts", unique_id, Some(actor)).await? {
        Ok(())
    } else {
        Err(AppError::not_found("Post", unique_id))
    }
}

pub async fn list(
    db: &PgPool,
    filter: &PostFilterInput,
    published_only: bool,
    page: Page,
) -> AppResult<Paginated<PostEntity>> {
    let push_where = |qb: &mut QueryBuilder<Postgres>| {
        qb.push(" WHERE p.is_deleted = false");
        let status = if published_only {
            Some(PostStatus::Published)
        } else {
            filter.status
        };
        if let Some(status) = status {
            qb.push(format_args!(" AND p.status = '{}'", status.as_str()));
        }
        if let Some(locale) = filter.locale.as_deref().filter(|l| !l.is_empty()) {
            qb.push(" AND p.locale = ").push_bind(locale.to_owned());
        }
        if let Some(search) = filter.search.as_deref().filter(|s| !s.is_empty()) {
            let pattern = like_pattern(search);
            qb.push(" AND (p.title ILIKE ")
                .push_bind(pattern.clone())
                .push(" OR p.slug ILIKE ")
                .push_bind(pattern)
                .push(")");
        }
    };
    let mut select = QueryBuilder::new(format!("SELECT {COLUMNS} FROM {FROM}"));
    push_where(&mut select);
    select.push(if published_only {
        " ORDER BY p.published_at DESC NULLS LAST, p.id DESC"
    } else {
        " ORDER BY p.created_at DESC, p.id DESC"
    });
    page.push_limit(&mut select);

    let mut count = QueryBuilder::new("SELECT count(*) FROM posts p");
    push_where(&mut count);

    let (rows, total) = tokio::try_join!(
        select.build_query_as::<PostEntity>().fetch_all(db),
        count.build_query_scalar::<i64>().fetch_one(db),
    )?;
    Ok(page.wrap(rows, total))
}

#[derive(Default)]
pub struct ContentQuery;

#[Object]
impl ContentQuery {
    /// Published posts, for anyone.
    async fn get_published_posts(
        &self,
        ctx: &Context<'_>,
        locale: Option<String>,
        pagination: Option<PaginationInput>,
    ) -> AppResult<PostListResponse> {
        ctx.rate_limit(Tier::List, "getPublishedPosts", None)
            .await?;
        let page = Page::from_input(pagination)?;
        let filter = PostFilterInput {
            locale,
            ..Default::default()
        };
        Ok(list(&ctx.state().db, &filter, true, page).await?.into())
    }

    async fn get_post_by_slug(
        &self,
        ctx: &Context<'_>,
        slug: String,
        locale: Option<String>,
    ) -> AppResult<PostEntity> {
        let locale = locale.unwrap_or_else(|| DEFAULT_LOCALE.to_owned());
        find_published_by_slug(&ctx.state().db, &slug, &locale).await
    }

    async fn get_posts(
        &self,
        ctx: &Context<'_>,
        filter: Option<PostFilterInput>,
        pagination: Option<PaginationInput>,
    ) -> AppResult<PostListResponse> {
        ctx.rate_limit(Tier::List, "getPosts", None).await?;
        ctx.require(keys::CONTENT_READ, &[]).await?;
        let page = Page::from_input(pagination)?;
        let filter = filter.unwrap_or_default();
        Ok(list(&ctx.state().db, &filter, false, page).await?.into())
    }

    async fn get_post(&self, ctx: &Context<'_>, unique_id: String) -> AppResult<PostEntity> {
        ctx.require(keys::CONTENT_READ, &[]).await?;
        find(&ctx.state().db, &unique_id).await
    }
}

#[derive(Default)]
pub struct ContentMutation;

#[Object]
impl ContentMutation {
    async fn create_post(
        &self,
        ctx: &Context<'_>,
        input: CreatePostInput,
    ) -> AppResult<PostMutationResponse> {
        let actor = ctx.require(keys::CONTENT_MANAGE, &[]).await?.id;
        let data = create(ctx.state(), input, actor).await?;
        Ok(PostMutationResponse {
            message: ctx.t("success.POST_CREATE"),
            data,
        })
    }

    async fn update_post(
        &self,
        ctx: &Context<'_>,
        input: UpdatePostInput,
    ) -> AppResult<PostMutationResponse> {
        let actor = ctx.require(keys::CONTENT_MANAGE, &[]).await?.id;
        let data = update(ctx.state(), input, actor).await?;
        Ok(PostMutationResponse {
            message: ctx.t("success.POST_UPDATE"),
            data,
        })
    }

    async fn delete_post(
        &self,
        ctx: &Context<'_>,
        unique_id: String,
    ) -> AppResult<DeletePostResponse> {
        let actor = ctx.require(keys::CONTENT_MANAGE, &[]).await?.id;
        delete(ctx.state(), &unique_id, actor).await?;
        Ok(DeletePostResponse {
            message: ctx.t("success.POST_DELETE"),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugifies_like_the_nestjs_helper() {
        assert_eq!(slugify("Café au lait!"), "cafe-au-lait");
        assert_eq!(slugify("  --Hello,   World--  "), "hello-world");
        assert_eq!(slugify("Ünïcödé Ångström"), "unicode-angstrom");
        assert_eq!(slugify("日本語"), "");
        assert_eq!(slugify(&"a".repeat(100)).len(), 80);
    }

    #[test]
    fn strips_scripts_and_unsafe_urls() {
        let clean = sanitize(
            r#"<h1>Hi</h1><script>alert(1)</script><p onclick="x()">Body <a href="javascript:alert(1)" rel="nofollow">x</a></p><img src="https://x.test/a.png" onerror="x()"><iframe src="https://evil"></iframe>"#,
        );
        assert_eq!(
            clean,
            r#"<h1>Hi</h1><p>Body <a rel="nofollow">x</a></p><img src="https://x.test/a.png">"#
        );
    }
}
