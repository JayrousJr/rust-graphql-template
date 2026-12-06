use rust_graphql_template::config::Config;
use rust_graphql_template::{db, seed};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    dotenvy::dotenv().ok();
    let config = Config::from_env()?;
    let db = db::connect(&config.database_url).await?;
    db::migrate(&db).await?;

    let demo_users = !config.is_production();
    seed::run(&db, demo_users).await?;
    if demo_users {
        println!(
            "Seeded demo accounts: {} / {} (password: {}) — development only.",
            seed::DEMO_ADMIN_EMAIL,
            seed::DEMO_USER_EMAIL,
            seed::DEMO_PASSWORD
        );
    } else {
        println!("Skipping demo accounts (NODE_ENV=production).");
    }
    println!("Seeding complete");
    Ok(())
}
