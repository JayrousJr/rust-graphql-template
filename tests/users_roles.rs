mod common;

use common::{PASSWORD, TestApp, code, key};
use serde_json::{Value, json};
use sqlx::PgPool;

const GET_USERS: &str = "query($f: UserFilterInput, $o: UserOrderInput, $p: PaginationInput) {
  getUsers(filter: $f, orderBy: $o, pagination: $p) { total page limit totalPages hasNextPage hasPrevPage data { email role { name } } }
}";

#[sqlx::test]
async fn me_returns_the_signed_in_user_without_internal_ids(db: PgPool) {
    let app = TestApp::new(db).await;
    let token = app.user("bob@test.dev", "USER").await;
    let data = app
        .ok(Some(&token), "{ me { uniqueId email preferredLocale role { name permissions { name } } allPermissions { name } } }", Value::Null)
        .await;
    assert_eq!(data["me"]["email"], "bob@test.dev");
    assert_eq!(data["me"]["role"]["permissions"], json!([]));
    assert_eq!(data["me"]["uniqueId"].as_str().unwrap().len(), 36);

    let error = app.err(None, "{ me { email } }", Value::Null).await;
    assert_eq!(code(&error), "UNAUTHENTICATED");
}

#[sqlx::test]
async fn lists_users_with_filters_ordering_and_pages(db: PgPool) {
    let app = TestApp::new(db).await;
    let admin = app.admin().await;
    for email in ["carol@test.dev", "bob@test.dev", "dave@test.dev"] {
        app.user(email, "USER").await;
    }

    let vars = json!({ "f": { "role": "USER" }, "o": { "field": "EMAIL", "direction": "ASC" }, "p": { "page": 1, "limit": 2 } });
    let page = &app.ok(Some(&admin), GET_USERS, vars).await["getUsers"];
    assert_eq!(page["total"], 3);
    assert_eq!(page["totalPages"], 2);
    assert_eq!(page["hasNextPage"], true);
    assert_eq!(page["hasPrevPage"], false);
    let emails: Vec<_> = page["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|u| u["email"].as_str().unwrap())
        .collect();
    assert_eq!(emails, ["bob@test.dev", "carol@test.dev"]);

    let page = &app
        .ok(Some(&admin), GET_USERS, json!({ "f": { "email": "DAV" } }))
        .await["getUsers"];
    assert_eq!(page["total"], 1);
}

#[sqlx::test]
async fn rejects_out_of_range_pagination(db: PgPool) {
    let app = TestApp::new(db).await;
    let admin = app.admin().await;
    let error = app
        .err(
            Some(&admin),
            GET_USERS,
            json!({ "p": { "page": 0, "limit": 500 } }),
        )
        .await;
    assert_eq!(code(&error), "BAD_USER_INPUT");
    let fields: Vec<_> = error["extensions"]["errors"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["field"].clone())
        .collect();
    assert_eq!(fields, [json!("page"), json!("limit")]);
}

#[sqlx::test]
async fn says_which_permission_is_missing(db: PgPool) {
    let app = TestApp::new(db).await;
    let token = app.user("bob@test.dev", "USER").await;
    let error = app.err(Some(&token), GET_USERS, Value::Null).await;
    assert_eq!(code(&error), "FORBIDDEN");
    assert_eq!(key(&error), "errors.missing_permission");
    assert_eq!(
        error["extensions"]["details"]["requiredPermission"],
        "users.read"
    );
    assert_eq!(
        error["message"],
        "You need the 'users.read' permission to do this."
    );
}

#[sqlx::test]
async fn direct_grants_take_effect_immediately(db: PgPool) {
    let app = TestApp::new(db).await;
    let admin = app.admin().await;
    let token = app.user("bob@test.dev", "USER").await;
    assert_eq!(
        code(&app.err(Some(&token), GET_USERS, Value::Null).await),
        "FORBIDDEN"
    );

    let bob: String =
        sqlx::query_scalar("SELECT unique_id FROM users WHERE email = 'bob@test.dev'")
            .fetch_one(app.db())
            .await
            .unwrap();
    let grant = "mutation($i: SetUserPermissionsInput!) { setUserPermissions(setUserPermissionsInput: $i) { data { permissions { name } allPermissions { name } } } }";
    let data = app
        .ok(
            Some(&admin),
            grant,
            json!({ "i": { "userUniqueId": bob, "permissionNames": ["users.read"] } }),
        )
        .await;
    assert_eq!(
        data["setUserPermissions"]["data"]["allPermissions"],
        json!([{ "name": "users.read" }])
    );

    app.ok(Some(&token), GET_USERS, Value::Null).await;

    let error = app
        .err(Some(&admin), grant, json!({ "i": { "userUniqueId": bob, "permissionNames": ["users.read", "made.up", "also.fake"] } }))
        .await;
    assert_eq!(key(&error), "errors.permissions_not_found");
    assert_eq!(
        error["extensions"]["details"]["missing"],
        json!(["made.up", "also.fake"])
    );
}

#[sqlx::test]
async fn creates_updates_and_deletes_users(db: PgPool) {
    let app = TestApp::new(db).await;
    let admin = app.admin().await;
    let create = "mutation($i: CreateUserInput!) { createUser(createUserInput: $i) { message data { uniqueId email isActive emailVerifiedAt role { name } } } }";
    let data = app
        .ok(Some(&admin), create, json!({ "i": { "email": "new@test.dev", "password": PASSWORD, "firstName": "N", "lastName": "U", "roleName": "ADMIN" } }))
        .await;
    let user = &data["createUser"]["data"];
    assert_eq!(
        data["createUser"]["message"],
        "User has been created successiful"
    );
    assert_eq!(user["role"]["name"], "ADMIN");
    let id = user["uniqueId"].as_str().unwrap().to_owned();

    let error = app
        .err(Some(&admin), create, json!({ "i": { "email": "x@test.dev", "password": PASSWORD, "firstName": "N", "lastName": "U", "roleName": "GHOST" } }))
        .await;
    assert_eq!(code(&error), "NOT_FOUND");
    assert_eq!(error["message"], "Role 'GHOST' was not found.");

    let update = "mutation($i: UpdateUserInput!) { updateUser(updateUserInput: $i) { data { firstName preferredLocale } } }";
    let data = app
        .ok(
            Some(&admin),
            update,
            json!({ "i": { "uniqueId": id, "firstName": "Renamed", "preferredLocale": "sw" } }),
        )
        .await;
    assert_eq!(
        data["updateUser"]["data"],
        json!({ "firstName": "Renamed", "preferredLocale": "sw" })
    );

    let error = app
        .err(
            Some(&admin),
            update,
            json!({ "i": { "uniqueId": id, "email": "admin@test.dev" } }),
        )
        .await;
    assert_eq!(code(&error), "CONFLICT");
    assert_eq!(error["extensions"]["errors"][0]["field"], "email");

    let delete = "mutation($id: String!) { deleteUser(uniqueId: $id) { message } }";
    app.ok(Some(&admin), delete, json!({ "id": id })).await;
    let error = app.err(Some(&admin), delete, json!({ "id": id })).await;
    assert_eq!(code(&error), "NOT_FOUND");
    assert_eq!(
        error["extensions"]["details"],
        json!({ "resource": "User", "uniqueId": id })
    );

    let missing = app
        .err(
            Some(&admin),
            update,
            json!({ "i": { "uniqueId": id, "firstName": "Ghost" } }),
        )
        .await;
    assert_eq!(code(&missing), "NOT_FOUND");
}

#[sqlx::test]
async fn a_signed_in_users_language_wins_over_headers(db: PgPool) {
    let app = TestApp::new(db).await;
    let token = app.user("bob@test.dev", "USER").await;
    sqlx::query("UPDATE users SET preferred_locale = 'sw'")
        .execute(app.db())
        .await
        .unwrap();
    let error = app.err(Some(&token), GET_USERS, Value::Null).await;
    assert_eq!(
        error["message"],
        "Unahitaji ruhusa ya 'users.read' kufanya hivi."
    );
}

#[sqlx::test]
async fn assigns_roles(db: PgPool) {
    let app = TestApp::new(db).await;
    let admin = app.admin().await;
    let token = app.user("bob@test.dev", "USER").await;
    let bob: String =
        sqlx::query_scalar("SELECT unique_id FROM users WHERE email = 'bob@test.dev'")
            .fetch_one(app.db())
            .await
            .unwrap();
    let assign = "mutation($i: AssignUserRoleInput!) { assignUserRole(assignUserRoleInput: $i) { data { role { name } } } }";
    let data = app
        .ok(
            Some(&admin),
            assign,
            json!({ "i": { "userUniqueId": bob, "roleName": "ADMIN" } }),
        )
        .await;
    assert_eq!(data["assignUserRole"]["data"]["role"]["name"], "ADMIN");

    // The role is read on every request, so the promotion applies to Bob's
    // existing token, and so does the demotion he then makes himself.
    app.ok(
        Some(&token),
        assign,
        json!({ "i": { "userUniqueId": bob, "roleName": "USER" } }),
    )
    .await;
    let error = app
        .err(
            Some(&token),
            assign,
            json!({ "i": { "userUniqueId": bob, "roleName": "ADMIN" } }),
        )
        .await;
    assert_eq!(code(&error), "FORBIDDEN");
}

#[sqlx::test]
async fn manages_roles_and_their_permissions(db: PgPool) {
    let app = TestApp::new(db).await;
    let admin = app.admin().await;
    let create = "mutation($i: CreateRoleInput!) { createRole(createRoleInput: $i) { data { uniqueId name permissions { name } } } }";
    let data = app
        .ok(Some(&admin), create, json!({ "i": { "name": "EDITOR", "description": "Writes posts", "permissionNames": ["content.read", "content.manage"] } }))
        .await;
    let role = &data["createRole"]["data"];
    let names: Vec<_> = role["permissions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["name"].as_str().unwrap())
        .collect();
    assert_eq!(names.len(), 2);
    let id = role["uniqueId"].as_str().unwrap().to_owned();

    let error = app
        .err(Some(&admin), create, json!({ "i": { "name": "EDITOR" } }))
        .await;
    assert_eq!(code(&error), "CONFLICT");

    let update = "mutation($i: UpdateRoleInput!) { updateRole(updateRoleInput: $i) { data { name permissions { name } } } }";
    let data = app
        .ok(Some(&admin), update, json!({ "i": { "uniqueId": id, "name": "WRITER", "permissionNames": ["content.read"] } }))
        .await;
    assert_eq!(
        data["updateRole"]["data"],
        json!({ "name": "WRITER", "permissions": [{ "name": "content.read" }] })
    );

    let roles = app
        .ok(
            Some(&admin),
            r#"{ getRoles(filter: { name: "WRI" }) { total data { name } } }"#,
            Value::Null,
        )
        .await;
    assert_eq!(roles["getRoles"]["total"], 1);

    let delete = "mutation($id: String!) { deleteRole(uniqueId: $id) { message } }";
    app.ok(Some(&admin), delete, json!({ "id": id })).await;
    assert_eq!(
        code(&app.err(Some(&admin), delete, json!({ "id": id })).await),
        "NOT_FOUND"
    );
}

#[sqlx::test]
async fn lists_every_permission(db: PgPool) {
    let app = TestApp::new(db).await;
    let admin = app.admin().await;
    let data = app
        .ok(
            Some(&admin),
            "{ getAllPermissions { name description } }",
            Value::Null,
        )
        .await;
    let all = data["getAllPermissions"].as_array().unwrap();
    assert_eq!(
        all.len(),
        rust_graphql_template::permissions::ALL_PERMISSIONS.len()
    );
    assert!(all.contains(&json!({ "name": "users.create", "description": "Create users" })));
}
