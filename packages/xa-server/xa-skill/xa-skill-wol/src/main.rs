#[tokio::main]
async fn main() -> anyhow::Result<()> {
    xa_skill_wol::run().await
}
