#[tokio::main]
async fn main() -> anyhow::Result<()> {
    xa_skill_webhook::run().await
}
