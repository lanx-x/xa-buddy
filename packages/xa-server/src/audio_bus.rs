//! Shared PCM audio processing bus.
//!
//! Raw speaker uplink chunks are normalized once to canonical 16 kHz mono S16_LE
//! and run through an ordered chain of pluggable [`AudioProcessor`] stages before
//! being fanned out to consumers (skill audio sessions and the optional `xa-voice`
//! engine). Downlink PCM from skills also traverses the bus before reaching the
//! speaker. This keeps optional extensions such as `xa-voice` AEC/noise suppression
//! reusable across channels without making `xa-voice` a required dependency.

use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use tracing::debug;

use crate::audio_pcm::normalize_to_s16_mono_16k;

#[derive(Debug, Clone)]
pub struct AudioFrame {
    pub device_id: String,
    pub stream_id: u32,
    /// Canonical 16 kHz mono S16_LE PCM bytes.
    pub pcm: Vec<u8>,
}

#[async_trait]
pub trait AudioProcessor: Send + Sync {
    fn name(&self) -> &'static str;

    /// Process an uplink microphone frame. Return `None` to drop the frame.
    async fn process_uplink(&self, frame: AudioFrame) -> Option<AudioFrame> {
        Some(frame)
    }

    /// Process a downlink playback frame. Return `None` to drop the frame.
    async fn process_downlink(&self, frame: AudioFrame) -> Option<AudioFrame> {
        Some(frame)
    }
}

#[derive(Debug, Clone)]
struct UplinkFormat {
    stream_id: u32,
    sample_rate: u32,
    channels: u8,
    format: String,
    s32_shift: u8,
}

pub struct AudioBus {
    formats: RwLock<HashMap<String, UplinkFormat>>,
    processors: RwLock<Vec<Arc<dyn AudioProcessor>>>,
}

impl Default for AudioBus {
    fn default() -> Self {
        Self::new()
    }
}

impl AudioBus {
    pub fn new() -> Self {
        Self {
            formats: RwLock::new(HashMap::new()),
            processors: RwLock::new(Vec::new()),
        }
    }

    #[allow(dead_code)]
    pub fn register_processor(&self, processor: Arc<dyn AudioProcessor>) {
        let mut guard = self
            .processors
            .write()
            .unwrap_or_else(|e| e.into_inner());
        guard.push(processor);
    }

    #[allow(dead_code)]
    pub fn unregister_processor(&self, name: &str) {
        let mut guard = self
            .processors
            .write()
            .unwrap_or_else(|e| e.into_inner());
        guard.retain(|processor| processor.name() != name);
    }

    #[allow(dead_code)]
    pub fn processor_names(&self) -> Vec<String> {
        self.processors
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|processor| processor.name().to_string())
            .collect()
    }

    pub fn on_uplink_start(
        &self,
        device_id: &str,
        stream_id: u32,
        sample_rate: u32,
        channels: u8,
        format: String,
        s32_shift: u8,
    ) {
        let mut guard = self.formats.write().unwrap_or_else(|e| e.into_inner());
        guard.insert(
            device_id.to_string(),
            UplinkFormat {
                stream_id,
                sample_rate,
                channels,
                format,
                s32_shift,
            },
        );
    }

    pub fn on_uplink_stop(&self, device_id: &str, stream_id: u32) {
        let mut guard = self.formats.write().unwrap_or_else(|e| e.into_inner());
        if guard
            .get(device_id)
            .is_some_and(|format| format.stream_id == stream_id)
        {
            guard.remove(device_id);
        }
    }

    pub fn on_device_disconnected(&self, device_id: &str) {
        self.formats
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(device_id);
    }

    pub async fn process_uplink_frame(
        &self,
        device_id: &str,
        stream_id: u32,
        payload: &[u8],
    ) -> Option<AudioFrame> {
        let normalized = {
            let guard = self.formats.read().unwrap_or_else(|e| e.into_inner());
            let format = guard.get(device_id)?;
            if format.stream_id != stream_id {
                return None;
            }
            normalize_to_s16_mono_16k(
                payload,
                format.sample_rate,
                format.channels,
                &format.format,
                format.s32_shift,
            )
        };
        if normalized.is_empty() {
            return None;
        }
        let frame = AudioFrame {
            device_id: device_id.to_string(),
            stream_id,
            pcm: normalized,
        };
        self.run_uplink_processors(frame).await
    }

    pub async fn process_downlink(&self, device_id: &str, pcm: Vec<u8>) -> Option<Vec<u8>> {
        if pcm.is_empty() {
            return Some(pcm);
        }
        let frame = AudioFrame {
            device_id: device_id.to_string(),
            stream_id: 0,
            pcm,
        };
        let mut frame = frame;
        let processors = self
            .processors
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        for processor in processors {
            match processor.process_downlink(frame).await {
                Some(next) => frame = next,
                None => {
                    debug!(
                        device_id,
                        processor = processor.name(),
                        "audio bus dropped downlink frame"
                    );
                    return None;
                }
            }
        }
        Some(frame.pcm)
    }

    async fn run_uplink_processors(&self, mut frame: AudioFrame) -> Option<AudioFrame> {
        let device_id = frame.device_id.clone();
        let processors = self
            .processors
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        for processor in processors {
            match processor.process_uplink(frame).await {
                Some(next) => frame = next,
                None => {
                    debug!(
                        %device_id,
                        processor = processor.name(),
                        "audio bus dropped uplink frame"
                    );
                    return None;
                }
            }
        }
        Some(frame)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TagProcessor {
        name: &'static str,
        uplink_tag: u8,
        downlink_tag: u8,
    }

    #[async_trait]
    impl AudioProcessor for TagProcessor {
        fn name(&self) -> &'static str {
            self.name
        }
        async fn process_uplink(&self, mut frame: AudioFrame) -> Option<AudioFrame> {
            frame.pcm.push(self.uplink_tag);
            Some(frame)
        }
        async fn process_downlink(&self, mut frame: AudioFrame) -> Option<AudioFrame> {
            frame.pcm.push(self.downlink_tag);
            Some(frame)
        }
    }

    struct DropProcessor;

    #[async_trait]
    impl AudioProcessor for DropProcessor {
        fn name(&self) -> &'static str {
            "drop"
        }
        async fn process_uplink(&self, _frame: AudioFrame) -> Option<AudioFrame> {
            None
        }
    }

    #[tokio::test]
    async fn normalizes_once_and_runs_processors_in_order_for_uplink_and_downlink() {
        let bus = AudioBus::new();
        bus.register_processor(Arc::new(TagProcessor {
            name: "one",
            uplink_tag: 1,
            downlink_tag: 11,
        }));
        bus.register_processor(Arc::new(TagProcessor {
            name: "two",
            uplink_tag: 2,
            downlink_tag: 22,
        }));
        assert_eq!(bus.processor_names(), vec!["one", "two"]);

        let raw: Vec<u8> = [100i16, 200]
            .into_iter()
            .flat_map(i16::to_le_bytes)
            .collect();
        bus.on_uplink_start("dev", 7, 16_000, 1, "S16_LE".into(), 0);
        let frame = bus.process_uplink_frame("dev", 7, &raw).await.unwrap();
        assert_eq!(frame.device_id, "dev");
        assert_eq!(frame.stream_id, 7);
        assert_eq!(&frame.pcm[..raw.len()], raw.as_slice());
        assert_eq!(&frame.pcm[raw.len()..], &[1, 2]);

        let down = bus
            .process_downlink("dev", vec![9, 8])
            .await
            .unwrap();
        assert_eq!(down, vec![9, 8, 11, 22]);

        bus.on_uplink_stop("dev", 7);
        assert!(bus.process_uplink_frame("dev", 7, &raw).await.is_none());
    }

    #[tokio::test]
    async fn processor_can_drop_frames_and_unregister() {
        let bus = AudioBus::new();
        bus.register_processor(Arc::new(DropProcessor));
        bus.on_uplink_start("dev", 1, 16_000, 1, "S16_LE".into(), 0);
        assert!(bus.process_uplink_frame("dev", 1, &[0, 0]).await.is_none());
        bus.unregister_processor("drop");
        assert!(bus.process_uplink_frame("dev", 1, &[0, 0]).await.is_some());
    }
}
