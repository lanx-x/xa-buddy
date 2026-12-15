use std::path::Path;

use anyhow::{Result, bail};

fn resolve_skill_name() -> Option<String> {
    if let Ok(id) = std::env::var("XA_SKILL_ID") {
        let trimmed = id.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    let arg0 = std::env::args().next()?;
    let fname = Path::new(&arg0).file_name()?.to_str()?;
    Some(fname.strip_suffix(".exe").unwrap_or(fname).to_string())
}

#[tokio::main]
async fn main() -> Result<()> {
    let name = resolve_skill_name().unwrap_or_default();
    match name.as_str() {
        "echo" | "xa-skill-echo" => xa_skill_echo::run().await,
        "llm" | "xa-skill-llm" => xa_skill_llm::run().await,
        "music" | "xa-skill-music" => xa_skill_music::run().await,
        "radio" | "xa-skill-radio" => xa_skill_radio::run().await,
        "schedule" | "xa-skill-schedule" => xa_skill_schedule::run().await,
        "webhook" | "xa-skill-webhook" => xa_skill_webhook::run().await,
        other => bail!(
            "unknown built-in skill `{other}`; expected one of: echo, llm, music, radio, schedule, webhook (via XA_SKILL_ID or symlink argv[0])"
        ),
    }
}
