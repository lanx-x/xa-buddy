//! Shared PCM audio processing bus.
//!
//! Raw speaker uplink chunks are normalized once to canonical 16 kHz mono S16_LE
//! and run through an ordered chain of pluggable [`AudioProcessor`] stages in a
//! per-device worker before being fanned out to registered [`AudioConsumer`]s
//! (skill audio sessions and the optional `xa-voice` engine). Downlink PCM from
//! skills traverses the same processors with its actual format metadata before
//! reaching the speaker. This keeps optional extensions such as `xa-voice`
//! AEC/noise suppression reusable across channels without making `xa-voice` a
//! required dependency.

use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use tokio::sync::mpsc;
use tracing::debug;

use xa_backend::ConnectionId;

use crate::audio_pcm::normalize_to_s16_mono_16k;

const UPLINK_QUEUE_CAP: usize = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioFormat {
    pub sample_rate: u32,
    pub channels: u8,
    pub format: SampleFormat,
}

impl AudioFormat {
    pub const fn canonical_uplink() -> Self {
        Self {
            sample_rate: 16_000,
            channels: 1,
            format: SampleFormat::S16Le,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SampleFormat {
    S16Le,
}

impl SampleFormat {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::S16Le => "S16_LE",
        }
    }
}

#[derive(Debug, Clone)]
pub struct AudioFrame {
    pub device_id: String,
    #[allow(dead_code)]
    pub stream_id: u32,
    /// PCM format metadata for the bytes carried in this frame.
    pub format: AudioFormat,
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

/// Stable identity of one microphone uplink stream. It includes both the
/// transport connection generation and a per-stream generation so stale
/// asynchronous PCM can never be mistaken for a newly started stream that
/// happens to reuse a numeric stream id.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct AudioStreamKey {
    pub connection_generation: ConnectionId,
    pub stream_generation: u64,
    pub stream_id: u32,
}

/// Consumer of normalized uplink audio. Consumers are registered on the bus so
/// adding a new audio feature does not require wiring every backend event in
/// `main.rs`.
pub trait AudioConsumer: Send + Sync {
    fn name(&self) -> &'static str;

    fn on_uplink_start(&self, device_id: &str, stream: AudioStreamKey);

    /// `pcm` is canonical 16 kHz mono S16_LE (`AudioFormat::canonical_uplink`)
    /// after normalization and processors.
    fn on_uplink_frame(
        &self,
        device_id: &str,
        stream: AudioStreamKey,
        sequence: u64,
        pcm: &[u8],
    );

    fn on_uplink_stop(&self, device_id: &str, stream: AudioStreamKey);

    fn on_device_disconnected(&self, _device_id: &str, _connection: ConnectionId) {}
}

/// Result of atomically inspecting the uplink binding for a connection.
/// Distinguishes a stale/unknown connection from a valid connection that has
/// not started an uplink stream yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CurrentUplink {
    StaleConnection,
    WaitingForStream,
    Active {
        stream: AudioStreamKey,
        next_sequence: u64,
    },
}

#[derive(Debug, Clone)]
struct UplinkFormat {
    stream: AudioStreamKey,
    sample_rate: u32,
    channels: u8,
    format: String,
    s32_shift: u8,
    next_sequence: u64,
}

struct UplinkJob {
    stream: AudioStreamKey,
    sequence: u64,
    payload: Vec<u8>,
}

#[cfg(test)]
static NEXT_UPLINK_STREAM_GENERATION: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(1);

pub struct AudioBus {
    connections: RwLock<HashMap<String, ConnectionId>>,
    formats: RwLock<HashMap<String, UplinkFormat>>,
    processors: RwLock<Vec<Arc<dyn AudioProcessor>>>,
    consumers: RwLock<Vec<Arc<dyn AudioConsumer>>>,
    uplink_jobs: RwLock<HashMap<String, mpsc::Sender<UplinkJob>>>,
}

impl Default for AudioBus {
    fn default() -> Self {
        Self::new()
    }
}

impl AudioBus {
    pub fn new() -> Self {
        Self {
            connections: RwLock::new(HashMap::new()),
            formats: RwLock::new(HashMap::new()),
            processors: RwLock::new(Vec::new()),
            consumers: RwLock::new(Vec::new()),
            uplink_jobs: RwLock::new(HashMap::new()),
        }
    }

    pub fn register_consumer(&self, consumer: Arc<dyn AudioConsumer>) {
        let mut guard = self.consumers.write().unwrap_or_else(|e| e.into_inner());
        if guard.iter().any(|existing| existing.name() == consumer.name()) {
            return;
        }
        guard.push(consumer);
    }

    fn consumers(&self) -> Vec<Arc<dyn AudioConsumer>> {
        self.consumers
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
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

    /// Registers the currently active transport connection for a device.
    /// Replacing a connection immediately invalidates all streams and queued
    /// frames owned by the previous connection without waiting for a separate
    /// Disconnected event.
    pub fn on_device_connected(&self, device_id: &str, connection: ConnectionId) {
        let mut connections = self
            .connections
            .write()
            .unwrap_or_else(|e| e.into_inner());
        let previous = connections.insert(device_id.to_string(), connection);
        if previous == Some(connection) {
            return;
        }
        let removed_format = {
            let mut formats = self.formats.write().unwrap_or_else(|e| e.into_inner());
            match formats.get(device_id) {
                Some(format) if format.stream.connection_generation != connection => {
                    formats.remove(device_id)
                }
                _ => None,
            }
        };
        self.uplink_jobs
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(device_id);
        drop(connections);
        if let Some(format) = removed_format {
            for consumer in self.consumers() {
                consumer.on_uplink_stop(device_id, format.stream);
            }
        }
    }

    #[cfg(test)]
    pub fn on_uplink_start(
        &self,
        device_id: &str,
        connection_generation: ConnectionId,
        stream_id: u32,
        sample_rate: u32,
        channels: u8,
        format: String,
        s32_shift: u8,
    ) {
        let stream_generation = NEXT_UPLINK_STREAM_GENERATION.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.on_uplink_start_with_generation(
            device_id,
            connection_generation,
            stream_generation,
            stream_id,
            sample_rate,
            channels,
            format,
            s32_shift,
        );
    }

    #[allow(clippy::too_many_arguments)]
    pub fn on_uplink_start_with_generation(
        &self,
        device_id: &str,
        connection_generation: ConnectionId,
        stream_generation: u64,
        stream_id: u32,
        sample_rate: u32,
        channels: u8,
        format: String,
        s32_shift: u8,
    ) {
        let stream = AudioStreamKey {
            connection_generation,
            stream_generation,
            stream_id,
        };
        let previous = {
            let connections = self
                .connections
                .read()
                .unwrap_or_else(|e| e.into_inner());
            if connections.get(device_id) != Some(&connection_generation) {
                debug!(
                    device_id,
                    connection = %connection_generation,
                    stream_id,
                    "ignoring uplink start from stale connection"
                );
                return;
            }
            let mut guard = self.formats.write().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = guard.get(device_id) {
                if existing.stream.connection_generation == connection_generation
                    && stream_generation <= existing.stream.stream_generation
                {
                    debug!(
                        device_id,
                        connection = %connection_generation,
                        stream_id,
                        stream_generation,
                        "ignoring duplicate or stale uplink start"
                    );
                    return;
                }
            }
            let previous = guard.insert(
                device_id.to_string(),
                UplinkFormat {
                    stream,
                    sample_rate,
                    channels,
                    format,
                    s32_shift,
                    next_sequence: 0,
                },
            );
            // Keep lock order connections -> formats, and release before
            // notifying consumers.
            previous.map(|format| format.stream)
        };
        if let Some(previous) = previous {
            if previous != stream {
                for consumer in self.consumers() {
                    consumer.on_uplink_stop(device_id, previous);
                }
            }
        }
        for consumer in self.consumers() {
            consumer.on_uplink_start(device_id, stream);
        }
    }

    pub fn on_uplink_stop(
        &self,
        device_id: &str,
        connection_generation: ConnectionId,
        stream_id: u32,
    ) {
        self.on_uplink_stop_with_generation(device_id, connection_generation, stream_id, 0);
    }

    pub fn on_uplink_stop_with_generation(
        &self,
        device_id: &str,
        connection_generation: ConnectionId,
        stream_id: u32,
        stream_generation: u64,
    ) {
        let removed = {
            let mut guard = self.formats.write().unwrap_or_else(|e| e.into_inner());
            match guard.get(device_id) {
                Some(format)
                    if format.stream.connection_generation == connection_generation
                        && format.stream.stream_id == stream_id
                        && (stream_generation == 0
                            || format.stream.stream_generation == stream_generation) =>
                {
                    guard.remove(device_id)
                }
                _ => None,
            }
        };
        if let Some(format) = removed {
            for consumer in self.consumers() {
                consumer.on_uplink_stop(device_id, format.stream);
            }
        }
    }

    pub fn on_device_disconnected(&self, device_id: &str, connection: Option<ConnectionId>) {
        // Keep the connections lock across format/job removal so a concurrent
        // reconnect cannot install a new stream that this stale disconnect then
        // removes. Lock order matches on_uplink_start: connections -> formats.
        let mut connections = self
            .connections
            .write()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(connection) = connection {
            if connections
                .get(device_id)
                .is_some_and(|current| *current != connection)
            {
                return;
            }
        }
        let removed_connection = connections.remove(device_id);
        let removed = {
            let mut formats = self.formats.write().unwrap_or_else(|e| e.into_inner());
            let removed = formats.remove(device_id);
            self.uplink_jobs
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .remove(device_id);
            removed
        };
        drop(connections);
        if let Some(format) = removed {
            for consumer in self.consumers() {
                consumer.on_uplink_stop(device_id, format.stream);
            }
        }
        if let Some(connection) = removed_connection {
            for consumer in self.consumers() {
                consumer.on_device_disconnected(device_id, connection);
            }
        }
    }

    /// Rebuilds the uplink stream for `connection` from an authoritative backend
    /// snapshot, for example after the global event broadcast reported `Lagged`.
    pub fn reconcile_uplink(
        &self,
        device_id: &str,
        connection: ConnectionId,
        desired: Option<&xa_backend::UplinkStreamState>,
    ) {
        let existing = {
            let connections = self
                .connections
                .read()
                .unwrap_or_else(|e| e.into_inner());
            if connections.get(device_id) != Some(&connection) {
                return;
            }
            self.formats
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .get(device_id)
                .map(|format| format.stream)
                .filter(|stream| stream.connection_generation == connection)
        };
        match desired.filter(|state| state.connection_generation == connection) {
            Some(state) => {
                if existing.is_some_and(|stream| {
                    stream.stream_generation == state.stream_generation
                        && stream.stream_id == state.stream_id
                }) {
                    return;
                }
                self.on_uplink_start_with_generation(
                    device_id,
                    connection,
                    state.stream_generation,
                    state.stream_id,
                    state.sample_rate,
                    state.channels,
                    state.format.clone(),
                    state.s32_shift,
                );
            }
            None => {
                if let Some(stream) = existing {
                    self.on_uplink_stop(device_id, connection, stream.stream_id);
                }
            }
        }
    }

    /// Queues an uplink frame for per-device asynchronous processing so slow
    /// audio processors cannot block the global backend event loop.
    pub fn submit_uplink_frame(
        self: &Arc<Self>,
        device_id: &str,
        connection_generation: ConnectionId,
        stream_generation: u64,
        stream_id: u32,
        payload: Vec<u8>,
    ) {
        let (stream, sequence) = {
            let connections = self
                .connections
                .read()
                .unwrap_or_else(|e| e.into_inner());
            if connections.get(device_id) != Some(&connection_generation) {
                return;
            }
            let mut formats = self.formats.write().unwrap_or_else(|e| e.into_inner());
            let Some(format) = formats.get_mut(device_id) else {
                return;
            };
            if format.stream.connection_generation != connection_generation
                || format.stream.stream_generation != stream_generation
                || format.stream.stream_id != stream_id
            {
                return;
            }
            let sequence = format.next_sequence;
            format.next_sequence = sequence.wrapping_add(1);
            (format.stream, sequence)
        };
        let tx = {
            let mut jobs = self.uplink_jobs.write().unwrap_or_else(|e| e.into_inner());
            if let Some(tx) = jobs.get(device_id) {
                tx.clone()
            } else {
                let (tx, mut rx) = mpsc::channel::<UplinkJob>(UPLINK_QUEUE_CAP);
                jobs.insert(device_id.to_string(), tx.clone());
                let bus = Arc::downgrade(self);
                let worker_device = device_id.to_string();
                tokio::spawn(async move {
                    while let Some(job) = rx.recv().await {
                        let Some(bus) = bus.upgrade() else {
                            break;
                        };
                        let _ = bus
                            .process_uplink_frame_with_sequence(
                                &worker_device,
                                job.stream,
                                job.sequence,
                                &job.payload,
                            )
                            .await;
                    }
                });
                tx
            }
        };
        if tx
            .try_send(UplinkJob {
                stream,
                sequence,
                payload,
            })
            .is_err()
        {
            debug!(device_id, stream_id, "audio bus uplink queue full; dropping frame");
        }
    }

    /// Currently registered uplink stream for a device. Audio-session capture can
    /// reuse an already-running stream (for example `xa-voice`) without waiting for
    /// another `AudioUplinkStart` event, so consumers must be able to bind to it
    /// when the session starts.
    /// Currently registered uplink stream identity and the sequence number that
    /// will be assigned to the next submitted frame, filtered by connection.
    #[cfg(test)]
    pub fn current_uplink_subscription(
        &self,
        device_id: &str,
        connection: ConnectionId,
    ) -> Option<(AudioStreamKey, u64)> {
        let connections = self
            .connections
            .read()
            .unwrap_or_else(|e| e.into_inner());
        if connections.get(device_id) != Some(&connection) {
            return None;
        }
        self.formats
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(device_id)
            .filter(|format| format.stream.connection_generation == connection)
            .map(|format| (format.stream, format.next_sequence))
    }

    /// Atomically binds a route to the current stream of `connection`. Holding
    /// the connection/format read locks while `activate` runs guarantees a
    /// concurrent `AudioUplinkStart` cannot slip between reading the snapshot
    /// and writing the consumer subscription.
    pub fn with_current_uplink<R>(
        &self,
        device_id: &str,
        connection: ConnectionId,
        activate: impl FnOnce(CurrentUplink) -> R,
    ) -> R {
        let connections = self
            .connections
            .read()
            .unwrap_or_else(|e| e.into_inner());
        let formats = self.formats.read().unwrap_or_else(|e| e.into_inner());
        let current = if connections.get(device_id) == Some(&connection) {
            match formats
                .get(device_id)
                .filter(|format| format.stream.connection_generation == connection)
            {
                Some(format) => CurrentUplink::Active {
                    stream: format.stream,
                    next_sequence: format.next_sequence,
                },
                None => CurrentUplink::WaitingForStream,
            }
        } else {
            CurrentUplink::StaleConnection
        };
        activate(current)
    }

    #[cfg(test)]
    pub async fn process_uplink_frame(
        &self,
        device_id: &str,
        stream_id: u32,
        payload: &[u8],
    ) -> Option<AudioFrame> {
        let stream = {
            let guard = self.formats.read().unwrap_or_else(|e| e.into_inner());
            guard
                .get(device_id)
                .filter(|format| format.stream.stream_id == stream_id)
                .map(|format| format.stream)?
        };
        self.process_uplink_frame_with_sequence(device_id, stream, 0, payload)
            .await
    }

    async fn process_uplink_frame_with_sequence(
        &self,
        device_id: &str,
        stream: AudioStreamKey,
        sequence: u64,
        payload: &[u8],
    ) -> Option<AudioFrame> {
        let normalized = {
            let guard = self.formats.read().unwrap_or_else(|e| e.into_inner());
            let format = guard.get(device_id)?;
            if format.stream != stream {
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
            stream_id: stream.stream_id,
            format: AudioFormat::canonical_uplink(),
            pcm: normalized,
        };
        let frame = self.run_uplink_processors(frame).await?;
        // Revalidate after asynchronous processors so a stream stop/replacement
        // during processing cannot deliver stale PCM to consumers.
        {
            let guard = self.formats.read().unwrap_or_else(|e| e.into_inner());
            if guard.get(device_id).map(|format| format.stream) != Some(stream) {
                return None;
            }
        }
        for consumer in self.consumers() {
            consumer.on_uplink_frame(&frame.device_id, stream, sequence, &frame.pcm);
        }
        Some(frame)
    }

    pub async fn process_downlink(
        &self,
        device_id: &str,
        pcm: Vec<u8>,
        format: AudioFormat,
    ) -> Option<Vec<u8>> {
        if pcm.is_empty() {
            return Some(pcm);
        }
        let frame = AudioFrame {
            device_id: device_id.to_string(),
            stream_id: 0,
            format,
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
        let format = frame.format;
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
                        sample_rate = format.sample_rate,
                        channels = format.channels,
                        encoding = format.format.as_str(),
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
        bus.on_device_connected("dev", ConnectionId(1));
        bus.on_uplink_start("dev", ConnectionId(1), 7, 16_000, 1, "S16_LE".into(), 0);
        let frame = bus.process_uplink_frame("dev", 7, &raw).await.unwrap();
        assert_eq!(frame.device_id, "dev");
        assert_eq!(frame.stream_id, 7);
        assert_eq!(frame.format, AudioFormat::canonical_uplink());
        assert_eq!(&frame.pcm[..raw.len()], raw.as_slice());
        assert_eq!(&frame.pcm[raw.len()..], &[1, 2]);

        let down = bus
            .process_downlink("dev", vec![9, 8], AudioFormat::canonical_uplink())
            .await
            .unwrap();
        assert_eq!(down, vec![9, 8, 11, 22]);

        bus.on_uplink_stop("dev", ConnectionId(1), 7);
        assert!(bus.process_uplink_frame("dev", 7, &raw).await.is_none());
    }

    #[tokio::test]
    async fn processor_can_drop_frames_and_unregister() {
        let bus = AudioBus::new();
        bus.register_processor(Arc::new(DropProcessor));
        bus.on_device_connected("dev", ConnectionId(1));
        bus.on_uplink_start("dev", ConnectionId(1), 1, 16_000, 1, "S16_LE".into(), 0);
        assert!(bus.process_uplink_frame("dev", 1, &[0, 0]).await.is_none());
        bus.unregister_processor("drop");
        assert!(bus.process_uplink_frame("dev", 1, &[0, 0]).await.is_some());
    }

    struct RecordingConsumer {
        frames: std::sync::Mutex<Vec<Vec<u8>>>,
        started: std::sync::atomic::AtomicUsize,
        stopped: std::sync::atomic::AtomicUsize,
    }

    impl RecordingConsumer {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                frames: std::sync::Mutex::new(Vec::new()),
                started: std::sync::atomic::AtomicUsize::new(0),
                stopped: std::sync::atomic::AtomicUsize::new(0),
            })
        }
    }

    impl AudioConsumer for RecordingConsumer {
        fn name(&self) -> &'static str {
            "recording"
        }
        fn on_uplink_start(&self, _device_id: &str, _stream: AudioStreamKey) {
            self.started
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        fn on_uplink_frame(
            &self,
            _device_id: &str,
            _stream: AudioStreamKey,
            _sequence: u64,
            pcm: &[u8],
        ) {
            self.frames.lock().unwrap().push(pcm.to_vec());
        }
        fn on_uplink_stop(&self, _device_id: &str, _stream: AudioStreamKey) {
            self.stopped
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        fn on_device_disconnected(&self, _device_id: &str, _connection: ConnectionId) {
            self.stopped
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }

    #[tokio::test]
    async fn submit_uplink_frame_dispatches_to_registered_consumers() {
        let bus = Arc::new(AudioBus::new());
        let consumer = RecordingConsumer::new();
        bus.register_consumer(consumer.clone());
        bus.on_device_connected("dev", ConnectionId(1));
        bus.on_uplink_start("dev", ConnectionId(1), 9, 16_000, 1, "S16_LE".into(), 0);
        let stream = bus
            .current_uplink_subscription("dev", ConnectionId(1))
            .unwrap()
            .0;
        bus.submit_uplink_frame(
            "dev",
            ConnectionId(1),
            stream.stream_generation,
            9,
            vec![1, 0, 2, 0],
        );
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(1);
        loop {
            if !consumer.frames.lock().unwrap().is_empty() {
                break;
            }
            assert!(tokio::time::Instant::now() < deadline, "frame timed out");
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert_eq!(*consumer.frames.lock().unwrap(), vec![vec![1, 0, 2, 0]]);
        bus.on_uplink_stop("dev", ConnectionId(1), 9);
        assert_eq!(consumer.started.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(consumer.stopped.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn stream_replacement_uses_distinct_identity_and_sequence() {
        let bus = Arc::new(AudioBus::new());
        let consumer = RecordingConsumer::new();
        bus.register_consumer(consumer.clone());
        bus.on_device_connected("dev", ConnectionId(1));
        bus.on_uplink_start("dev", ConnectionId(1), 9, 16_000, 1, "S16_LE".into(), 0);
        let first = bus
            .current_uplink_subscription("dev", ConnectionId(1))
            .unwrap();
        // Old connection generation is rejected once replaced.
        bus.on_device_connected("dev", ConnectionId(2));
        bus.on_uplink_start("dev", ConnectionId(1), 99, 16_000, 1, "S16_LE".into(), 0);
        bus.on_uplink_start("dev", ConnectionId(2), 10, 16_000, 1, "S16_LE".into(), 0);
        let second = bus
            .current_uplink_subscription("dev", ConnectionId(2))
            .unwrap();
        assert_ne!(first.0, second.0);
        bus.submit_uplink_frame("dev", ConnectionId(1), first.0.stream_generation, 9, vec![3, 0]);
        bus.submit_uplink_frame("dev", ConnectionId(2), second.0.stream_generation, 10, vec![4, 0]);
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(1);
        loop {
            if !consumer.frames.lock().unwrap().is_empty() {
                break;
            }
            assert!(tokio::time::Instant::now() < deadline, "frame timed out");
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        assert_eq!(*consumer.frames.lock().unwrap(), vec![vec![4, 0]]);
        // A restarted stream on the same connection gets a fresh generation.
        bus.on_uplink_start("dev", ConnectionId(2), 10, 16_000, 1, "S16_LE".into(), 0);
        let restarted = bus.current_uplink_subscription("dev", ConnectionId(2)).unwrap();
        assert_eq!(restarted.0.connection_generation, ConnectionId(2));
        assert_eq!(restarted.1, 0);
        assert_ne!(second.0, restarted.0);
    }
    #[tokio::test]
    async fn stale_connection_stream_is_rejected_and_route_activation_is_atomic() {
        let bus = Arc::new(AudioBus::new());
        let consumer = RecordingConsumer::new();
        bus.register_consumer(consumer.clone());
        bus.on_device_connected("dev", ConnectionId(7));
        assert_eq!(
            bus.with_current_uplink("dev", ConnectionId(6), |current| current),
            CurrentUplink::StaleConnection
        );
        assert_eq!(
            bus.with_current_uplink("dev", ConnectionId(7), |current| current),
            CurrentUplink::WaitingForStream
        );
        bus.on_uplink_start("dev", ConnectionId(6), 1, 16_000, 1, "S16_LE".into(), 0);
        assert!(bus.current_uplink_subscription("dev", ConnectionId(7)).is_none());
        bus.on_uplink_start("dev", ConnectionId(7), 1, 16_000, 1, "S16_LE".into(), 0);
        let snapshot = bus.with_current_uplink("dev", ConnectionId(7), |current| current);
        assert!(matches!(snapshot, CurrentUplink::Active { .. }));
        assert_eq!(consumer.started.load(std::sync::atomic::Ordering::SeqCst), 1);
        // Replacing the connection removes the old stream immediately.
        bus.on_device_connected("dev", ConnectionId(8));
        assert!(bus.current_uplink_subscription("dev", ConnectionId(8)).is_none());
        assert_eq!(consumer.stopped.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    struct BlockingProcessor {
        entered: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
        blocked_once: std::sync::atomic::AtomicBool,
    }

    #[async_trait]
    impl AudioProcessor for BlockingProcessor {
        fn name(&self) -> &'static str {
            "blocking"
        }
        async fn process_uplink(&self, frame: AudioFrame) -> Option<AudioFrame> {
            if !self
                .blocked_once
                .swap(true, std::sync::atomic::Ordering::SeqCst)
            {
                self.entered.notify_one();
                self.release.notified().await;
            }
            Some(frame)
        }
    }

    #[tokio::test]
    async fn reconcile_uplink_rebuilds_and_clears_stream_from_snapshot() {
        let bus = Arc::new(AudioBus::new());
        let consumer = RecordingConsumer::new();
        bus.register_consumer(consumer.clone());
        bus.on_device_connected("dev", ConnectionId(5));
        let state = xa_backend::UplinkStreamState {
            connection_generation: ConnectionId(5),
            stream_generation: 77,
            stream_id: 11,
            sample_rate: 16_000,
            channels: 1,
            format: "S16_LE".into(),
            s32_shift: 0,
        };
        bus.reconcile_uplink("dev", ConnectionId(5), Some(&state));
        let (stream, _) = bus
            .current_uplink_subscription("dev", ConnectionId(5))
            .expect("reconciled stream must be registered");
        assert_eq!(stream.stream_id, 11);
        assert_eq!(consumer.started.load(std::sync::atomic::Ordering::SeqCst), 1);

        bus.reconcile_uplink("dev", ConnectionId(5), None);
        assert!(bus
            .current_uplink_subscription("dev", ConnectionId(5))
            .is_none());
        assert_eq!(consumer.stopped.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn stale_disconnect_does_not_clear_replacement_connection_stream() {
        let bus = Arc::new(AudioBus::new());
        bus.on_device_connected("dev", ConnectionId(1));
        bus.on_uplink_start("dev", ConnectionId(1), 7, 16_000, 1, "S16_LE".into(), 0);
        bus.on_device_connected("dev", ConnectionId(2));
        bus.on_uplink_start("dev", ConnectionId(2), 8, 16_000, 1, "S16_LE".into(), 0);
        bus.on_device_disconnected("dev", Some(ConnectionId(1)));
        let (stream, _) = bus
            .current_uplink_subscription("dev", ConnectionId(2))
            .expect("stale disconnect must not remove the newer connection stream");
        assert_eq!(stream.stream_id, 8);
    }

    #[tokio::test]
    async fn stale_stream_generation_start_and_frame_are_ignored() {
        let bus = Arc::new(AudioBus::new());
        let consumer = RecordingConsumer::new();
        bus.register_consumer(consumer.clone());
        bus.on_device_connected("dev", ConnectionId(1));
        bus.on_uplink_start_with_generation(
            "dev",
            ConnectionId(1),
            10,
            5,
            16_000,
            1,
            "S16_LE".into(),
            0,
        );
        let initial = bus
            .current_uplink_subscription("dev", ConnectionId(1))
            .unwrap();
        assert_eq!(initial.1, 0);
        bus.submit_uplink_frame("dev", ConnectionId(1), 10, 5, vec![1, 0]);
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(1);
        loop {
            if !consumer.frames.lock().unwrap().is_empty() {
                break;
            }
            assert!(tokio::time::Instant::now() < deadline, "frame timed out");
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        let after_frame = bus
            .current_uplink_subscription("dev", ConnectionId(1))
            .unwrap();
        assert_eq!(after_frame, (initial.0, 1));

        // Older start generation must not replace the active stream.
        bus.on_uplink_start_with_generation(
            "dev",
            ConnectionId(1),
            9,
            6,
            24_000,
            2,
            "S16_LE".into(),
            0,
        );
        assert_eq!(
            bus.current_uplink_subscription("dev", ConnectionId(1))
                .unwrap(),
            (initial.0, 1)
        );
        // Duplicate start of the same generation must not reset the sequence.
        bus.on_uplink_start_with_generation(
            "dev",
            ConnectionId(1),
            10,
            5,
            16_000,
            1,
            "S16_LE".into(),
            0,
        );
        assert_eq!(
            bus.current_uplink_subscription("dev", ConnectionId(1))
                .unwrap(),
            (initial.0, 1)
        );
        // A frame stamped with an older generation is dropped.
        bus.submit_uplink_frame("dev", ConnectionId(1), 9, 5, vec![2, 0]);
        bus.submit_uplink_frame("dev", ConnectionId(1), 10, 5, vec![3, 0]);
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(1);
        loop {
            if consumer.frames.lock().unwrap().len() == 2 {
                break;
            }
            assert!(tokio::time::Instant::now() < deadline, "frame timed out");
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert_eq!(
            *consumer.frames.lock().unwrap(),
            vec![vec![1, 0], vec![3, 0]]
        );
    }

    #[tokio::test]
    async fn stale_stop_generation_does_not_remove_restarted_stream_with_same_id() {
        let bus = Arc::new(AudioBus::new());
        let consumer = RecordingConsumer::new();
        bus.register_consumer(consumer.clone());
        bus.on_device_connected("dev", ConnectionId(1));
        bus.on_uplink_start_with_generation(
            "dev",
            ConnectionId(1),
            10,
            5,
            16_000,
            1,
            "S16_LE".into(),
            0,
        );
        bus.on_uplink_start_with_generation(
            "dev",
            ConnectionId(1),
            11,
            5,
            16_000,
            1,
            "S16_LE".into(),
            0,
        );
        bus.on_uplink_stop_with_generation("dev", ConnectionId(1), 5, 10);
        let (stream, _) = bus
            .current_uplink_subscription("dev", ConnectionId(1))
            .expect("replacement stream with the same id must survive a stale stop");
        assert_eq!(stream.stream_generation, 11);
        bus.on_uplink_stop_with_generation("dev", ConnectionId(1), 5, 11);
        assert!(bus
            .current_uplink_subscription("dev", ConnectionId(1))
            .is_none());
    }

    #[tokio::test]
    async fn stream_replacement_during_slow_processor_drops_stale_frame() {
        let bus = Arc::new(AudioBus::new());
        let consumer = RecordingConsumer::new();
        bus.register_consumer(consumer.clone());
        let processor = Arc::new(BlockingProcessor {
            entered: Arc::new(tokio::sync::Notify::new()),
            release: Arc::new(tokio::sync::Notify::new()),
            blocked_once: std::sync::atomic::AtomicBool::new(false),
        });
        bus.register_processor(processor.clone());
        bus.on_device_connected("dev", ConnectionId(1));
        bus.on_uplink_start("dev", ConnectionId(1), 1, 16_000, 1, "S16_LE".into(), 0);
        let entered = processor.entered.notified();
        tokio::pin!(entered);
        let stream = bus
            .current_uplink_subscription("dev", ConnectionId(1))
            .unwrap()
            .0;
        bus.submit_uplink_frame(
            "dev",
            ConnectionId(1),
            stream.stream_generation,
            1,
            vec![1, 0],
        );
        tokio::time::timeout(std::time::Duration::from_secs(1), entered)
            .await
            .unwrap();
        // Restart the stream while the old frame is still being processed.
        bus.on_uplink_start("dev", ConnectionId(1), 1, 16_000, 1, "S16_LE".into(), 0);
        processor.release.notify_one();
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        assert!(
            consumer.frames.lock().unwrap().is_empty(),
            "stale frame delivered after stream replacement"
        );
    }

}
