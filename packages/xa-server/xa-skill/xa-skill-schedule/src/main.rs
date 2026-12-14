#[tokio::main]
async fn main() -> anyhow::Result<()> {
    xa_skill_schedule::run().await
}
