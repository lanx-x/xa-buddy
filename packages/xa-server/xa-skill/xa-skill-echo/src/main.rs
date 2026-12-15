#[tokio::main]
async fn main() -> anyhow::Result<()> {
    xa_skill_echo::run().await
}
