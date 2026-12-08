use std::collections::HashMap;

use async_graphql::{Context, InputObject, Object, SimpleObject};
use axum::Router;
use axum::extract::State;
use axum::http::header;
use axum::response::IntoResponse;
use axum::routing::get;
use sqlx::AssertSqlSafe;
use sqlx::{FromRow, PgConnection, PgPool};

use crate::app::AppState;
use crate::common::{Page, Paginated, PaginationInput, Timestamp, new_unique_id, soft_delete};
use crate::error::{AppError, AppResult, Validation};
use crate::graphql::CtxExt;
use crate::permissions::keys;
use crate::rate_limit::Tier;
use crate::{list_response, message_response, mutation_response};

pub const REDIRECT_STATUSES: [i32; 4] = [301, 302, 307, 308];

#[derive(SimpleObject, FromRow, Debug, Clone, PartialEq, Eq)]
pub struct RedirectEntity {
    #[graphql(skip)]
    pub id: i32,
    pub unique_id: String,
    pub from_path: String,
    pub to_path: String,
    pub status_code: i32,
    /// Times the redirect was served; zero for a long while means it can go
    pub hit_count: i32,
    pub is_active: bool,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
}

const COLUMNS: &str = "r.id, r.unique_id, r.from_path, r.to_path, r.status_code, r.hit_count, \
     r.is_active, r.created_at, r.updated_at";

#[derive(SimpleObject, Debug, Clone, PartialEq, Eq)]
pub struct ResolvedRedirect {
    pub to_path: String,
    pub status_code: i32,
}

list_response!(RedirectListResponse, RedirectEntity);
mutation_response!(RedirectMutationResponse, RedirectEntity);
message_response!(DeleteRedirectResponse);

#[derive(InputObject, Debug, Clone)]
pub struct CreateRedirectInput {
    /// Source path, e.g. /blog/old-slug
    pub from_path: String,
    pub to_path: String,
    #[graphql(default = 301)]
    pub status_code: Option<i32>,
}

pub fn validate_redirect(from_path: &str, to_path: &str, status_code: i32) -> AppResult<()> {
    let mut v = Validation::new();
    v.check("fromPath", from_path.starts_with('/'), "isPath");
    v.check("toPath", !to_path.trim().is_empty(), "isNotEmpty");
    v.check("toPath", to_path != from_path, "notSelfRedirect");
    let allowed = REDIRECT_STATUSES.map(|s| s.to_string()).join(", ");
    v.check_with(
        "statusCode",
        REDIRECT_STATUSES.contains(&status_code),
        "isIn",
        &[("values", &allowed)],
    );
    v.finish()
}

/// Creates or revives the redirect for `from_path`.
pub async fn upsert(
    db: &mut PgConnection,
    from_path: &str,
    to_path: &str,
    status_code: i32,
    actor: i32,
) -> AppResult<RedirectEntity> {
    Ok(sqlx::query_as::<_, RedirectEntity>(AssertSqlSafe(format!(
        "INSERT INTO redirects AS r (unique_id, from_path, to_path, status_code, created_by_id, updated_at) \
         VALUES ($1, $2, $3, $4, $5, $6) \
         ON CONFLICT (from_path) DO UPDATE SET to_path = EXCLUDED.to_path, status_code = EXCLUDED.status_code, \
         is_deleted = false, deleted_at = NULL, deleted_by_id = NULL, updated_at = EXCLUDED.updated_at, \
         updated_by_id = EXCLUDED.created_by_id \
         RETURNING {COLUMNS}"
    )))
    .bind(new_unique_id())
    .bind(from_path)
    .bind(to_path)
    .bind(status_code)
    .bind(actor)
    .bind(Timestamp::now())
    .fetch_one(db)
    .await?)
}

/// A page moved from `from` to `to`: redirect the old URL, point older
/// redirects straight at the new one instead of chaining, and drop any
/// redirect away from the new URL, which is live again.
pub async fn moved(db: &mut PgConnection, from: &str, to: &str, actor: i32) -> AppResult<()> {
    upsert(db, from, to, 301, actor).await?;
    sqlx::query(
        "UPDATE redirects SET to_path = $1, updated_at = $3, updated_by_id = $4 \
         WHERE to_path = $2 AND is_deleted = false",
    )
    .bind(to)
    .bind(from)
    .bind(Timestamp::now())
    .bind(actor)
    .execute(&mut *db)
    .await?;
    sqlx::query(
        "UPDATE redirects SET is_deleted = true, deleted_at = $2, deleted_by_id = $3, updated_at = $2 \
         WHERE from_path = $1 AND is_deleted = false",
    )
    .bind(to)
    .bind(Timestamp::now())
    .bind(actor)
    .execute(&mut *db)
    .await?;
    Ok(())
}

/// Looks up a moved URL and counts the hit, without touching `updated_at`.
pub async fn resolve(db: &PgPool, path: &str) -> AppResult<Option<ResolvedRedirect>> {
    let found: Option<(String, i32)> = sqlx::query_as(
        "UPDATE redirects SET hit_count = hit_count + 1 \
         WHERE from_path = $1 AND is_deleted = false AND is_active = true RETURNING to_path, status_code",
    )
    .bind(path)
    .fetch_optional(db)
    .await?;
    Ok(found.map(|(to_path, status_code)| ResolvedRedirect {
        to_path,
        status_code,
    }))
}

pub async fn list(db: &PgPool, page: Page) -> AppResult<Paginated<RedirectEntity>> {
    let (rows, total) = tokio::try_join!(
        sqlx::query_as::<_, RedirectEntity>(AssertSqlSafe(format!(
            "SELECT {COLUMNS} FROM redirects r WHERE r.is_deleted = false \
             ORDER BY r.created_at DESC, r.id DESC LIMIT $1 OFFSET $2"
        )))
        .bind(page.limit)
        .bind(page.offset())
        .fetch_all(db),
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM redirects WHERE is_deleted = false")
            .fetch_one(db),
    )?;
    Ok(page.wrap(rows, total))
}

/// Routes the SPA serves that are always indexable: path, changefreq, priority.
const STATIC_ROUTES: &[(&str, &str, &str)] = &[("/", "weekly", "1.0"), ("/blog", "daily", "0.8")];

pub fn escape_xml(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for c in value.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            c => out.push(c),
        }
    }
    out
}

#[derive(FromRow, Debug, Clone)]
pub struct IndexablePost {
    pub slug: String,
    pub locale: String,
    pub translation_key: String,
    pub updated_at: Timestamp,
    pub published_at: Option<Timestamp>,
}

/// The static public routes plus published, indexable posts. Translations
/// of a post are listed as `xhtml:link` alternates of each other.
pub fn render_sitemap(site_url: &str, posts: &[IndexablePost]) -> String {
    let site = site_url.trim_end_matches('/');
    let mut groups: HashMap<&str, Vec<&IndexablePost>> = HashMap::new();
    for post in posts {
        groups.entry(&post.translation_key).or_default().push(post);
    }

    let mut urls: Vec<String> = STATIC_ROUTES
        .iter()
        .map(|(path, changefreq, priority)| {
            format!(
                "  <url>\n    <loc>{}</loc>\n    <changefreq>{changefreq}</changefreq>\n    <priority>{priority}</priority>\n  </url>",
                escape_xml(&format!("{site}{path}"))
            )
        })
        .collect();

    for post in posts {
        let alternates = groups[post.translation_key.as_str()]
            .iter()
            .map(|alt| {
                format!(
                    "    <xhtml:link rel=\"alternate\" hreflang=\"{}\" href=\"{}\" />",
                    escape_xml(&alt.locale),
                    escape_xml(&format!("{site}/blog/{}", alt.slug))
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        urls.push(format!(
            "  <url>\n    <loc>{}</loc>\n    <lastmod>{}</lastmod>\n    <changefreq>monthly</changefreq>\n    <priority>0.7</priority>\n{alternates}\n  </url>",
            escape_xml(&format!("{site}/blog/{}", post.slug)),
            post.published_at.unwrap_or(post.updated_at).to_iso()
        ));
    }

    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<urlset xmlns=\"http://www.sitemaps.org/schemas/sitemap/0.9\" xmlns:xhtml=\"http://www.w3.org/1999/xhtml\">\n{}\n</urlset>",
        urls.join("\n")
    )
}

/// Only the public surface is crawlable.
pub fn render_robots(sitemap_url: &str) -> String {
    [
        "User-agent: *",
        "Allow: /",
        "Disallow: /dashboard",
        "Disallow: /settings",
        "Disallow: /users",
        "Disallow: /roles",
        "Disallow: /campaigns",
        "Disallow: /subscribers",
        "Disallow: /visitors",
        "Disallow: /auth/",
        "",
        &format!("Sitemap: {sitemap_url}"),
        "",
    ]
    .join("\n")
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/sitemap.xml", get(sitemap))
        .route("/robots.txt", get(robots))
}

/// Every published, indexable post, with alternate-language links.
#[utoipa::path(get, path = "/sitemap.xml", tag = "seo",
    responses((status = 200, content_type = "application/xml", body = String)))]
async fn sitemap(State(state): State<AppState>) -> AppResult<impl IntoResponse> {
    let posts: Vec<IndexablePost> = sqlx::query_as(
        "SELECT slug, locale, translation_key, updated_at, published_at FROM posts \
         WHERE status = 'PUBLISHED' AND no_index = false AND is_deleted = false \
         ORDER BY published_at DESC NULLS LAST, id DESC",
    )
    .fetch_all(&state.db)
    .await?;
    Ok((
        [
            (header::CONTENT_TYPE, "application/xml"),
            (header::CACHE_CONTROL, "public, max-age=3600"),
        ],
        render_sitemap(&state.config.frontend_url, &posts),
    ))
}

/// Allows everything and points crawlers at the sitemap.
#[utoipa::path(get, path = "/robots.txt", tag = "seo",
    responses((status = 200, content_type = "text/plain", body = String)))]
async fn robots(State(state): State<AppState>) -> impl IntoResponse {
    (
        [
            (header::CONTENT_TYPE, "text/plain"),
            (header::CACHE_CONTROL, "public, max-age=86400"),
        ],
        render_robots(&state.config.sitemap_url),
    )
}

#[derive(Default)]
pub struct SeoQuery;

#[Object]
impl SeoQuery {
    /// For the SPA's not-found route: has this path moved?
    async fn resolve_redirect(
        &self,
        ctx: &Context<'_>,
        path: String,
    ) -> AppResult<Option<ResolvedRedirect>> {
        resolve(&ctx.state().db, &path).await
    }

    async fn get_redirects(
        &self,
        ctx: &Context<'_>,
        pagination: Option<PaginationInput>,
    ) -> AppResult<RedirectListResponse> {
        ctx.rate_limit(Tier::List, "getRedirects", None).await?;
        ctx.require(keys::SEO_MANAGE, &[]).await?;
        let page = Page::from_input(pagination)?;
        Ok(list(&ctx.state().db, page).await?.into())
    }
}

#[derive(Default)]
pub struct SeoMutation;

#[Object]
impl SeoMutation {
    async fn create_redirect(
        &self,
        ctx: &Context<'_>,
        input: CreateRedirectInput,
    ) -> AppResult<RedirectMutationResponse> {
        let actor = ctx.require(keys::SEO_MANAGE, &[]).await?.id;
        let status_code = input.status_code.unwrap_or(301);
        validate_redirect(&input.from_path, &input.to_path, status_code)?;
        let mut conn = ctx.state().db.acquire().await?;
        let data = upsert(
            &mut conn,
            &input.from_path,
            &input.to_path,
            status_code,
            actor,
        )
        .await?;
        Ok(RedirectMutationResponse {
            message: ctx.t("success.REDIRECT_CREATE"),
            data,
        })
    }

    async fn delete_redirect(
        &self,
        ctx: &Context<'_>,
        unique_id: String,
    ) -> AppResult<DeleteRedirectResponse> {
        let actor = ctx.require(keys::SEO_MANAGE, &[]).await?.id;
        if !soft_delete(&ctx.state().db, "redirects", &unique_id, Some(actor)).await? {
            return Err(AppError::not_found("Redirect", &unique_id));
        }
        Ok(DeleteRedirectResponse {
            message: ctx.t("success.REDIRECT_DELETE"),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn post(slug: &str, locale: &str, key: &str) -> IndexablePost {
        IndexablePost {
            slug: slug.into(),
            locale: locale.into(),
            translation_key: key.into(),
            updated_at: Timestamp::parse("2024-01-02T03:04:05Z").unwrap(),
            published_at: None,
        }
    }

    #[test]
    fn links_translations_as_alternates() {
        let xml = render_sitemap(
            "https://site.test/",
            &[
                post("hello", "en", "k1"),
                post("habari", "sw", "k1"),
                post("solo", "en", "k2"),
            ],
        );
        assert!(xml.starts_with("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<urlset"));
        assert!(xml.contains("<loc>https://site.test/</loc>\n    <changefreq>weekly</changefreq>\n    <priority>1.0</priority>"));
        assert!(xml.contains("<lastmod>2024-01-02T03:04:05.000Z</lastmod>"));
        assert_eq!(
            xml.matches("hreflang=\"sw\" href=\"https://site.test/blog/habari\"")
                .count(),
            2
        );
        assert_eq!(
            xml.matches("href=\"https://site.test/blog/solo\"").count(),
            1
        );
    }

    #[test]
    fn escapes_urls_in_xml() {
        assert_eq!(escape_xml("a&b<'\">"), "a&amp;b&lt;&apos;&quot;&gt;");
    }

    #[test]
    fn validates_redirects() {
        assert!(validate_redirect("/old", "/new", 301).is_ok());
        let err = validate_redirect("old", "old", 200).unwrap_err();
        let fields: Vec<_> = err.fields.iter().map(|f| f.field.as_str()).collect();
        assert_eq!(fields, ["fromPath", "toPath", "statusCode"]);
    }

    #[test]
    fn robots_points_at_the_sitemap() {
        let robots = render_robots("https://site.test/sitemap.xml");
        assert!(robots.contains("Disallow: /auth/\n\nSitemap: https://site.test/sitemap.xml\n"));
    }
}
