pub mod generic_linux;
pub mod xiaomi;

use std::path::Path;
use std::sync::Arc;

use tracing::info;

use crate::config::AgentConfig;
use crate::platform::SpeakerPlatform;

/// Automatically detects the host speaker platform.
/// Returns `XiaomiPlatform` when Xiaomi firmware binaries are present,
/// otherwise falls back to vendor-agnostic `GenericLinuxPlatform`.
pub fn detect_platform(config: &AgentConfig) -> Arc<dyn SpeakerPlatform> {
    let is_xiaomi = Path::new("/usr/bin/mico_aivs_lab").exists()
        || Path::new("/usr/bin/micocfg_model").exists()
        || Path::new("/usr/sbin/micocfg_model").exists();

    if is_xiaomi {
        info!("detected Xiaomi speaker platform");
        Arc::new(xiaomi::XiaomiPlatform::new(config))
    } else {
        info!("using generic Linux speaker platform");
        Arc::new(generic_linux::GenericLinuxPlatform::new(config))
    }
}
