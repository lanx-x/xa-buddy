//! Shared PCM audio processing bus.
//!
//! Uplink processing is explicitly split into two stages inside a per-device worker:
//! 1. **Stage 1 (Format normalization & hardware-reference AEC3)**: raw speaker
//!    uplink chunks are normalized to canonical 16 kHz mono `S16_LE`. Streams
//!    carrying a hardware-synchronized playback reference (`echo_reference`)
//!    run through a per-stream server-side WebRTC AEC3 worker before dropping
//!    the reference channel; if AEC3 is unavailable or fails, the stream
//!    strictly degrades to mic-only extraction (never mixing the reference
//!    channel) and notifies consumers so sessions can switch to half-duplex.
//! 2. **Stage 2 (Post-processing & fan-out)**: canonical mono [`AudioFrame`]s
//!    traverse the pluggable [`AudioProcessor`] chain and are fanned out to
//!    registered [`AudioConsumer`]s (skill audio sessions and optional `xa-voice`).
//!
//! Downlink PCM from skills traverses the same [`AudioProcessor`] chain with its
//! actual format metadata before reaching the speaker.

use std::collections::HashMap;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use tokio::sync::{mpsc, Notify};
use tracing::{debug, error, warn};

use xa_agent_protocol::{
    is_canonical_echo_reference_format, EchoReferenceSpec, ECHO_REF_MIC_CHANNEL,
};
use xa_backend::ConnectionId;

use crate::audio_aec::{Aec3Worker, AecWorkerError};
use crate::audio_pcm::{
    decode_canonical_echo_ref_pair, extract_single_channel_s16_16k, normalize_to_s16_mono_16k,
};

const UPLINK_QUEUE_CAP: usize = 32;
const MAX_AEC_RESTARTS: u8 = 1;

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

    /// Called when an uplink stream starts without server-side AEC (plain PCM).
    /// Sessions requiring echo-referenced AEC use this to degrade if a stream
    /// replacement silently drops echo cancellation.
    fn on_uplink_started_plain(&self, _device_id: &str, _stream: AudioStreamKey) {}

    /// Called when an uplink stream that declared a hardware playback reference
    /// could not initialize or sustain server-side AEC3 and degraded to
    /// mic-only delivery.
    fn on_uplink_aec_degraded(&self, _device_id: &str, _stream: AudioStreamKey) {}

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
        aec_degraded: bool,
    },
}

/// Outcome of waiting for an uplink stream's server-side AEC3 worker to become
/// ready before announcing a full-duplex session to a skill.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AecReadiness {
    Ready,
    Degraded,
    StaleConnection,
}

enum UplinkProcessingMode {
    /// Standard raw microphone stream without a hardware echo reference channel.
    Plain,
    /// Stream carries a hardware-synchronized `(mic, reference)` channel pair
    /// processed by a dedicated server-side WebRTC AEC3 worker.
    EchoCancel {
        spec: EchoReferenceSpec,
        worker: Aec3Worker,
        restarts_remaining: u8,
    },
    /// Stream declared an echo reference channel, but server-side AEC3 is
    /// unavailable/failed. Extract only `mic_channel` so the playback reference
    /// is strictly excluded and active sessions degrade to half-duplex gating.
    MicOnlyFallback {
        mic_channel: u8,
        mic_gain_db: i8,
    },
    /// Stream declared an unusable echo reference layout where even the
    /// microphone channel cannot be safely identified; drop all frames.
    Disabled,
}

impl UplinkProcessingMode {
    fn is_aec_degraded(&self) -> bool {
        matches!(self, Self::MicOnlyFallback { .. } | Self::Disabled)
    }
}

struct UplinkFormat {
    stream: AudioStreamKey,
    sample_rate: u32,
    channels: u8,
    format: String,
    s32_shift: u8,
    mode: UplinkProcessingMode,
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
    /// Highest applied uplink lifecycle revision per device/connection.
    /// Both `AudioUplinkStart` and `AudioUplinkStop` advance this revision so a
    /// stale `UplinkSnapshot { active: None }` can never erase a newer stream.
    uplink_revisions: RwLock<HashMap<String, (ConnectionId, u64)>>,
    /// High-water `stream_generation` per device/connection, retained across
    /// stream stops so a late/reordered older `AudioUplinkStart` cannot
    /// resurrect a stopped stream.
    max_stream_generations: RwLock<HashMap<String, (ConnectionId, u64)>>,
    processors: RwLock<Vec<Arc<dyn AudioProcessor>>>,
    consumers: RwLock<Vec<Arc<dyn AudioConsumer>>>,
    uplink_jobs: RwLock<HashMap<String, mpsc::Sender<UplinkJob>>>,
    uplink_notify: Arc<Notify>,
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
            uplink_revisions: RwLock::new(HashMap::new()),
            max_stream_generations: RwLock::new(HashMap::new()),
            processors: RwLock::new(Vec::new()),
            consumers: RwLock::new(Vec::new()),
            uplink_jobs: RwLock::new(HashMap::new()),
            uplink_notify: Arc::new(Notify::new()),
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
            self.uplink_revisions
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .remove(device_id);
            self.max_stream_generations
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .remove(device_id);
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
        self.uplink_notify.notify_waiters();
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
            None,
        );
    }

    #[cfg(test)]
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
        echo_reference: Option<EchoReferenceSpec>,
    ) {
        self.on_uplink_start_with_revision(
            device_id,
            connection_generation,
            0,
            stream_generation,
            stream_id,
            sample_rate,
            channels,
            format,
            s32_shift,
            echo_reference,
        );
    }

    #[allow(clippy::too_many_arguments)]
    pub fn on_uplink_start_with_revision(
        &self,
        device_id: &str,
        connection_generation: ConnectionId,
        uplink_revision: u64,
        stream_generation: u64,
        stream_id: u32,
        sample_rate: u32,
        channels: u8,
        format: String,
        s32_shift: u8,
        echo_reference: Option<EchoReferenceSpec>,
    ) {
        let stream = AudioStreamKey {
            connection_generation,
            stream_generation,
            stream_id,
        };
        // Fast read-only pre-check so stale/duplicate starts do not spawn an
        // OS thread unnecessarily. Revalidated atomically under write lock below.
        {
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
            if uplink_revision > 0 {
                let revisions = self
                    .uplink_revisions
                    .read()
                    .unwrap_or_else(|e| e.into_inner());
                if let Some(&(conn, rev)) = revisions.get(device_id) {
                    if conn == connection_generation && uplink_revision <= rev {
                        debug!(
                            device_id,
                            connection = %connection_generation,
                            stream_id,
                            uplink_revision,
                            current_revision = rev,
                            "ignoring stale or duplicate uplink start revision"
                        );
                        return;
                    }
                }
            }
            let max_gens = self
                .max_stream_generations
                .read()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(&(conn, max_gen)) = max_gens.get(device_id) {
                if conn == connection_generation && stream_generation <= max_gen {
                    debug!(
                        device_id,
                        connection = %connection_generation,
                        stream_id,
                        stream_generation,
                        max_gen,
                        "ignoring duplicate or stale uplink start"
                    );
                    return;
                }
            }
        }

        // Spawn the AEC3 worker OUTSIDE all AudioBus locks so OS thread
        // creation never blocks other devices' uplink submissions or reads.
        let mode = match echo_reference {
            None => UplinkProcessingMode::Plain,
            Some(spec)
                if is_canonical_echo_reference_format(sample_rate, channels, &format, s32_shift) =>
            {
                match Aec3Worker::spawn(spec) {
                    Ok(worker) => UplinkProcessingMode::EchoCancel {
                        spec,
                        worker,
                        restarts_remaining: MAX_AEC_RESTARTS,
                    },
                    Err(err) => {
                        error!(
                            device_id,
                            stream_id,
                            error = %err,
                            "failed to spawn server AEC3 worker; degrading to mic-only half-duplex"
                        );
                        UplinkProcessingMode::MicOnlyFallback {
                            mic_channel: ECHO_REF_MIC_CHANNEL,
                            mic_gain_db: spec.mic_gain_db,
                        }
                    }
                }
            }
            Some(spec) => {
                error!(
                    device_id,
                    stream_id,
                    sample_rate,
                    channels,
                    format = %format,
                    s32_shift,
                    ?spec,
                    "non-canonical echo_reference uplink format (expected 16000Hz 2ch S16_LE); refusing to mix reference channel"
                );
                if sample_rate > 0
                    && channels >= 1
                    && matches!(
                        format.to_ascii_uppercase().as_str(),
                        "U8" | "S16_LE" | "S16_BE" | "S32_LE" | "FLOAT_LE"
                    )
                {
                    UplinkProcessingMode::MicOnlyFallback {
                        mic_channel: ECHO_REF_MIC_CHANNEL,
                        mic_gain_db: spec.mic_gain_db,
                    }
                } else {
                    UplinkProcessingMode::Disabled
                }
            }
        };
        let aec_degraded = mode.is_aec_degraded();
        let is_plain = matches!(mode, UplinkProcessingMode::Plain);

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
                    "ignoring uplink start from stale connection after worker spawn"
                );
                return;
            }
            let mut guard = self.formats.write().unwrap_or_else(|e| e.into_inner());
            let mut revisions = self
                .uplink_revisions
                .write()
                .unwrap_or_else(|e| e.into_inner());
            if uplink_revision > 0 {
                if let Some(&(conn, rev)) = revisions.get(device_id) {
                    if conn == connection_generation && uplink_revision <= rev {
                        debug!(
                            device_id,
                            connection = %connection_generation,
                            stream_id,
                            uplink_revision,
                            current_revision = rev,
                            "ignoring stale or duplicate uplink start revision after worker spawn"
                        );
                        return;
                    }
                }
            }
            let mut max_gens = self
                .max_stream_generations
                .write()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(&(conn, max_gen)) = max_gens.get(device_id) {
                if conn == connection_generation && stream_generation <= max_gen {
                    debug!(
                        device_id,
                        connection = %connection_generation,
                        stream_id,
                        stream_generation,
                        max_gen,
                        "ignoring duplicate or stale uplink start after worker spawn"
                    );
                    return;
                }
            }
            if uplink_revision > 0 {
                revisions.insert(device_id.to_string(), (connection_generation, uplink_revision));
            }
            max_gens.insert(device_id.to_string(), (connection_generation, stream_generation));
            let previous = guard.insert(
                device_id.to_string(),
                UplinkFormat {
                    stream,
                    sample_rate,
                    channels,
                    format,
                    s32_shift,
                    mode,
                    next_sequence: 0,
                },
            );
            // Keep lock order connections -> formats -> max_stream_generations,
            // and release before notifying consumers.
            previous.map(|format| format.stream)
        };
        self.uplink_notify.notify_waiters();
        if let Some(previous) = previous {
            if previous != stream {
                for consumer in self.consumers() {
                    consumer.on_uplink_stop(device_id, previous);
                }
            }
        }
        for consumer in self.consumers() {
            consumer.on_uplink_start(device_id, stream);
            if is_plain {
                consumer.on_uplink_started_plain(device_id, stream);
            }
            if aec_degraded {
                consumer.on_uplink_aec_degraded(device_id, stream);
            }
        }
    }

    #[cfg(test)]
    pub fn on_uplink_stop(
        &self,
        device_id: &str,
        connection_generation: ConnectionId,
        stream_id: u32,
    ) {
        self.on_uplink_stop_with_generation(device_id, connection_generation, stream_id, 0);
    }

    #[cfg(test)]
    pub fn on_uplink_stop_with_generation(
        &self,
        device_id: &str,
        connection_generation: ConnectionId,
        stream_id: u32,
        stream_generation: u64,
    ) {
        self.on_uplink_stop_with_revision(
            device_id,
            connection_generation,
            0,
            stream_id,
            stream_generation,
        );
    }

    pub fn on_uplink_stop_with_revision(
        &self,
        device_id: &str,
        connection_generation: ConnectionId,
        uplink_revision: u64,
        stream_id: u32,
        stream_generation: u64,
    ) {
        let removed = {
            let connections = self
                .connections
                .read()
                .unwrap_or_else(|e| e.into_inner());
            if connections.get(device_id) != Some(&connection_generation) {
                return;
            }
            let mut guard = self.formats.write().unwrap_or_else(|e| e.into_inner());
            let mut revisions = self
                .uplink_revisions
                .write()
                .unwrap_or_else(|e| e.into_inner());
            if uplink_revision > 0 {
                if let Some(&(conn, rev)) = revisions.get(device_id) {
                    if conn == connection_generation && uplink_revision <= rev {
                        return;
                    }
                }
                revisions.insert(
                    device_id.to_string(),
                    (connection_generation, uplink_revision),
                );
            }
            match guard.get(device_id) {
                Some(format)
                    if format.stream.connection_generation == connection_generation
                        && ((format.stream.stream_id == stream_id
                            && (stream_generation == 0
                                || format.stream.stream_generation == stream_generation))
                            || (uplink_revision > 0
                                && (stream_generation == 0
                                    || format.stream.stream_generation <= stream_generation))) =>
                {
                    guard.remove(device_id)
                }
                _ => None,
            }
        };
        if let Some(format) = removed {
            self.uplink_notify.notify_waiters();
            for consumer in self.consumers() {
                consumer.on_uplink_stop(device_id, format.stream);
            }
        }
    }

    pub fn on_device_disconnected(&self, device_id: &str, connection: Option<ConnectionId>) {
        // Keep the connections lock across format/job removal so a concurrent
        // reconnect cannot install a new stream that this stale disconnect then
        // removes. Lock order matches on_uplink_start:
        // connections -> formats -> uplink_revisions -> max_stream_generations.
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
            self.uplink_revisions
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .remove(device_id);
            self.max_stream_generations
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .remove(device_id);
            let removed = formats.remove(device_id);
            self.uplink_jobs
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .remove(device_id);
            removed
        };
        drop(connections);
        self.uplink_notify.notify_waiters();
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

    /// Rebuilds the uplink stream for `connection` from an authoritative,
    /// versioned backend snapshot, for example after the global event broadcast
    /// reported `Lagged`. Snapshots whose `revision` is older than or equal to
    /// the last applied lifecycle event are ignored so a stale `active: None`
    /// snapshot can never delete a newly started stream.
    pub fn reconcile_uplink(
        &self,
        device_id: &str,
        connection: ConnectionId,
        snapshot: &xa_backend::UplinkSnapshot,
    ) {
        if snapshot.connection_generation != connection {
            return;
        }
        match snapshot
            .active
            .as_ref()
            .filter(|state| state.connection_generation == connection)
        {
            Some(state) => {
                let already_current = {
                    let connections = self
                        .connections
                        .read()
                        .unwrap_or_else(|e| e.into_inner());
                    if connections.get(device_id) != Some(&connection) {
                        return;
                    }
                    let formats = self.formats.read().unwrap_or_else(|e| e.into_inner());
                    let revisions = self
                        .uplink_revisions
                        .read()
                        .unwrap_or_else(|e| e.into_inner());
                    let current_rev = revisions
                        .get(device_id)
                        .filter(|(conn, _)| *conn == connection)
                        .map(|(_, rev)| *rev)
                        .unwrap_or(0);
                    let rev_stale = snapshot.revision > 0 && snapshot.revision <= current_rev;
                    let same_stream = formats
                        .get(device_id)
                        .map(|format| format.stream)
                        .is_some_and(|stream| {
                            stream.connection_generation == connection
                                && stream.stream_generation == state.stream_generation
                                && stream.stream_id == state.stream_id
                        });
                    rev_stale || same_stream
                };
                if already_current {
                    return;
                }
                self.on_uplink_start_with_revision(
                    device_id,
                    connection,
                    snapshot.revision,
                    state.stream_generation,
                    state.stream_id,
                    state.sample_rate,
                    state.channels,
                    state.format.clone(),
                    state.s32_shift,
                    state.echo_reference,
                );
            }
            None => {
                let removed = {
                    let connections = self
                        .connections
                        .read()
                        .unwrap_or_else(|e| e.into_inner());
                    if connections.get(device_id) != Some(&connection) {
                        return;
                    }
                    let mut formats = self.formats.write().unwrap_or_else(|e| e.into_inner());
                    let mut revisions = self
                        .uplink_revisions
                        .write()
                        .unwrap_or_else(|e| e.into_inner());
                    let current_rev = revisions
                        .get(device_id)
                        .filter(|(conn, _)| *conn == connection)
                        .map(|(_, rev)| *rev)
                        .unwrap_or(0);
                    if snapshot.revision <= current_rev {
                        return;
                    }
                    revisions.insert(device_id.to_string(), (connection, snapshot.revision));
                    match formats.get(device_id) {
                        Some(format) if format.stream.connection_generation == connection => {
                            formats.remove(device_id)
                        }
                        _ => None,
                    }
                };
                if let Some(format) = removed {
                    self.uplink_notify.notify_waiters();
                    for consumer in self.consumers() {
                        consumer.on_uplink_stop(device_id, format.stream);
                    }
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
                    aec_degraded: format.mode.is_aec_degraded(),
                },
                None => CurrentUplink::WaitingForStream,
            }
        } else {
            CurrentUplink::StaleConnection
        };
        activate(current)
    }

    /// Waits until the target uplink stream for `connection` has confirmed
    /// server-side AEC3 readiness (or degraded to half-duplex), eliminating the
    /// startup race where `SessionStart { duplex: Full }` could be sent before
    /// the AEC3 worker finishes initializing or while an older plain stream is
    /// still registered.
    ///
    /// - When `expected_stream_id` is `Some(id)`, any stream with a different
    ///   `stream_id` is ignored until the target stream arrives.
    /// - When `require_echo_reference` is `true`, a `Plain` stream is NEVER
    ///   treated as `Ready`: if it matches `expected_stream_id` it degrades
    ///   immediately, otherwise we wait for the echo-referenced stream to arrive
    ///   (degrading on timeout).
    pub async fn await_uplink_aec_ready(
        &self,
        device_id: &str,
        connection: ConnectionId,
        expected_stream_id: Option<u32>,
        require_echo_reference: bool,
        timeout: Duration,
    ) -> AecReadiness {
        enum Step {
            Done(AecReadiness),
            WaitStream,
            WaitWorker {
                stream: AudioStreamKey,
                spec: EchoReferenceSpec,
                worker: Aec3Worker,
            },
        }
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let notified = self.uplink_notify.notified();
            let step = {
                let connections = self
                    .connections
                    .read()
                    .unwrap_or_else(|e| e.into_inner());
                if connections.get(device_id) != Some(&connection) {
                    Step::Done(AecReadiness::StaleConnection)
                } else {
                    let formats = self.formats.read().unwrap_or_else(|e| e.into_inner());
                    match formats
                        .get(device_id)
                        .filter(|format| format.stream.connection_generation == connection)
                    {
                        None => {
                            if require_echo_reference || expected_stream_id.is_some() {
                                Step::WaitStream
                            } else {
                                Step::Done(AecReadiness::Ready)
                            }
                        }
                        Some(format) => {
                            if expected_stream_id
                                .is_some_and(|target| format.stream.stream_id != target)
                            {
                                Step::WaitStream
                            } else {
                                match &format.mode {
                                    UplinkProcessingMode::Plain => {
                                        if require_echo_reference {
                                            if expected_stream_id.is_some() {
                                                // The exact stream bound to this capture has no
                                                // echo reference; degrade immediately.
                                                Step::Done(AecReadiness::Degraded)
                                            } else {
                                                // An older plain stream (e.g. xa-voice) may still
                                                // be draining before the new echo-ref stream arrives.
                                                Step::WaitStream
                                            }
                                        } else {
                                            Step::Done(AecReadiness::Ready)
                                        }
                                    }
                                    UplinkProcessingMode::MicOnlyFallback { .. }
                                    | UplinkProcessingMode::Disabled => {
                                        Step::Done(AecReadiness::Degraded)
                                    }
                                    UplinkProcessingMode::EchoCancel { spec, worker, .. } => {
                                        Step::WaitWorker {
                                            stream: format.stream,
                                            spec: *spec,
                                            worker: worker.clone(),
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            };

            match step {
                Step::Done(result) => return result,
                Step::WaitStream => {
                    if tokio::time::timeout_at(deadline, notified).await.is_err() {
                        warn!(
                            device_id,
                            connection = %connection,
                            ?expected_stream_id,
                            require_echo_reference,
                            "timed out waiting for target echo-referenced uplink stream; degrading session to half-duplex"
                        );
                        return AecReadiness::Degraded;
                    }
                }
                Step::WaitWorker {
                    stream,
                    spec,
                    worker,
                } => match tokio::time::timeout_at(deadline, worker.wait_ready()).await {
                    Ok(Ok(())) => {
                        let current = {
                            let connections = self
                                .connections
                                .read()
                                .unwrap_or_else(|e| e.into_inner());
                            if connections.get(device_id) != Some(&connection) {
                                Some(AecReadiness::StaleConnection)
                            } else {
                                let formats =
                                    self.formats.read().unwrap_or_else(|e| e.into_inner());
                                match formats.get(device_id) {
                                    Some(format) if format.stream == stream => {
                                        if format.mode.is_aec_degraded() {
                                            Some(AecReadiness::Degraded)
                                        } else {
                                            Some(AecReadiness::Ready)
                                        }
                                    }
                                    _ => None,
                                }
                            }
                        };
                        if let Some(result) = current {
                            return result;
                        }
                    }
                    Ok(Err(err)) => {
                        self.degrade_stream_to_mic_only(
                            device_id,
                            stream,
                            spec,
                            &err.to_string(),
                        );
                        return AecReadiness::Degraded;
                    }
                    Err(_) => {
                        self.degrade_stream_to_mic_only(
                            device_id,
                            stream,
                            spec,
                            "timed out waiting for AEC3 worker initialization",
                        );
                        return AecReadiness::Degraded;
                    }
                },
            }
        }
    }

    fn degrade_stream_to_mic_only(
        &self,
        device_id: &str,
        stream: AudioStreamKey,
        spec: EchoReferenceSpec,
        reason: &str,
    ) {
        let newly_degraded = {
            let mut guard = self.formats.write().unwrap_or_else(|e| e.into_inner());
            let Some(format) = guard.get_mut(device_id) else {
                return;
            };
            if format.stream != stream {
                return;
            }
            let newly = !format.mode.is_aec_degraded();
            format.mode = UplinkProcessingMode::MicOnlyFallback {
                mic_channel: ECHO_REF_MIC_CHANNEL,
                mic_gain_db: spec.mic_gain_db,
            };
            newly
        };
        if newly_degraded {
            error!(
                device_id,
                stream_id = stream.stream_id,
                error = %reason,
                "server AEC3 unavailable; degraded uplink to mic-only half-duplex"
            );
            for consumer in self.consumers() {
                consumer.on_uplink_aec_degraded(device_id, stream);
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn install_echo_cancel_worker_for_test(
        &self,
        device_id: &str,
        stream: AudioStreamKey,
        spec: EchoReferenceSpec,
        worker: Aec3Worker,
        restarts_remaining: u8,
    ) {
        self.max_stream_generations
            .write()
            .unwrap()
            .insert(device_id.to_string(), (stream.connection_generation, stream.stream_generation));
        self.formats.write().unwrap().insert(
            device_id.to_string(),
            UplinkFormat {
                stream,
                sample_rate: xa_agent_protocol::ECHO_REF_SAMPLE_RATE,
                channels: xa_agent_protocol::ECHO_REF_CHANNELS,
                format: xa_agent_protocol::ECHO_REF_FORMAT.to_string(),
                s32_shift: 0,
                mode: UplinkProcessingMode::EchoCancel {
                    spec,
                    worker,
                    restarts_remaining,
                },
                next_sequence: 0,
            },
        );
        self.uplink_notify.notify_waiters();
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
        enum PreparedUplink {
            Normalized(Vec<u8>),
            Aec {
                spec: EchoReferenceSpec,
                worker: Aec3Worker,
                mic: Vec<f32>,
                reference: Vec<f32>,
            },
        }
        let prepared = {
            let guard = self.formats.read().unwrap_or_else(|e| e.into_inner());
            let format = guard.get(device_id)?;
            if format.stream != stream {
                return None;
            }
            match &format.mode {
                UplinkProcessingMode::Plain => PreparedUplink::Normalized(
                    normalize_to_s16_mono_16k(
                        payload,
                        format.sample_rate,
                        format.channels,
                        &format.format,
                        format.s32_shift,
                    ),
                ),
                UplinkProcessingMode::EchoCancel { spec, worker, .. } => {
                    let (mic, reference) = decode_canonical_echo_ref_pair(payload)?;
                    PreparedUplink::Aec {
                        spec: *spec,
                        worker: worker.clone(),
                        mic,
                        reference,
                    }
                }
                UplinkProcessingMode::MicOnlyFallback {
                    mic_channel,
                    mic_gain_db,
                } => PreparedUplink::Normalized(extract_single_channel_s16_16k(
                    payload,
                    format.sample_rate,
                    format.channels,
                    &format.format,
                    format.s32_shift,
                    *mic_channel,
                    *mic_gain_db,
                )),
                UplinkProcessingMode::Disabled => return None,
            }
        };
        let normalized = match prepared {
            PreparedUplink::Normalized(pcm) => pcm,
            PreparedUplink::Aec {
                spec,
                worker,
                mic,
                reference,
            } => match worker.process(mic, reference).await {
                Ok(pcm) => pcm,
                Err(err) => {
                    self.handle_aec_failure(device_id, stream, spec, err, payload)
                        .await?
                }
            },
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

    /// Handles a runtime AEC3 worker failure: attempts one bounded respawn on
    /// transient processing errors (outside all locks), and otherwise degrades
    /// the stream to `MicOnlyFallback` (strictly excluding `reference_channel`)
    /// while notifying consumers to switch active sessions to half-duplex.
    async fn handle_aec_failure(
        &self,
        device_id: &str,
        stream: AudioStreamKey,
        spec: EchoReferenceSpec,
        err: AecWorkerError,
        payload: &[u8],
    ) -> Option<Vec<u8>> {
        let mut last_err = err;
        let can_respawn = matches!(last_err, AecWorkerError::ProcessFailed(_)) && {
            let guard = self.formats.read().unwrap_or_else(|e| e.into_inner());
            guard.get(device_id).is_some_and(|format| {
                format.stream == stream
                    && matches!(
                        format.mode,
                        UplinkProcessingMode::EchoCancel {
                            restarts_remaining,
                            ..
                        } if restarts_remaining > 0
                    )
            })
        };

        if can_respawn {
            match Aec3Worker::spawn(spec) {
                Ok(new_worker) => {
                    let retry_inputs = {
                        let mut guard = self.formats.write().unwrap_or_else(|e| e.into_inner());
                        match guard.get_mut(device_id) {
                            Some(format) if format.stream == stream => {
                                if let UplinkProcessingMode::EchoCancel {
                                    worker,
                                    restarts_remaining,
                                    ..
                                } = &mut format.mode
                                {
                                    if *restarts_remaining > 0 {
                                        *worker = new_worker.clone();
                                        *restarts_remaining -= 1;
                                        decode_canonical_echo_ref_pair(payload)
                                    } else {
                                        None
                                    }
                                } else {
                                    None
                                }
                            }
                            _ => return None,
                        }
                    };
                    if let Some((mic, reference)) = retry_inputs {
                        warn!(
                            device_id,
                            stream_id = stream.stream_id,
                            error = %last_err,
                            "restarted server AEC3 worker after runtime failure"
                        );
                        match new_worker.process(mic, reference).await {
                            Ok(pcm) => return Some(pcm),
                            Err(retry_err) => last_err = retry_err,
                        }
                    }
                }
                Err(spawn_err) => {
                    last_err = AecWorkerError::ProcessFailed(format!(
                        "{last_err}; respawn failed: {spawn_err}"
                    ));
                }
            }
        }

        let (newly_degraded, pcm) = {
            let mut guard = self.formats.write().unwrap_or_else(|e| e.into_inner());
            let format = guard.get_mut(device_id)?;
            if format.stream != stream {
                return None;
            }
            let newly_degraded = !format.mode.is_aec_degraded();
            format.mode = UplinkProcessingMode::MicOnlyFallback {
                mic_channel: ECHO_REF_MIC_CHANNEL,
                mic_gain_db: spec.mic_gain_db,
            };
            let pcm = extract_single_channel_s16_16k(
                payload,
                format.sample_rate,
                format.channels,
                &format.format,
                format.s32_shift,
                ECHO_REF_MIC_CHANNEL,
                spec.mic_gain_db,
            );
            (newly_degraded, pcm)
        };

        if newly_degraded {
            error!(
                device_id,
                stream_id = stream.stream_id,
                error = %last_err,
                "server AEC3 unavailable; degraded uplink to mic-only half-duplex"
            );
            for consumer in self.consumers() {
                consumer.on_uplink_aec_degraded(device_id, stream);
            }
        }
        Some(pcm)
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
        degraded: std::sync::atomic::AtomicUsize,
    }

    impl RecordingConsumer {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                frames: std::sync::Mutex::new(Vec::new()),
                started: std::sync::atomic::AtomicUsize::new(0),
                stopped: std::sync::atomic::AtomicUsize::new(0),
                degraded: std::sync::atomic::AtomicUsize::new(0),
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
        fn on_uplink_aec_degraded(&self, _device_id: &str, _stream: AudioStreamKey) {
            self.degraded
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
            echo_reference: None,
        };
        bus.reconcile_uplink(
            "dev",
            ConnectionId(5),
            &xa_backend::UplinkSnapshot {
                connection_generation: ConnectionId(5),
                revision: 1,
                active: Some(state),
            },
        );
        let (stream, _) = bus
            .current_uplink_subscription("dev", ConnectionId(5))
            .expect("reconciled stream must be registered");
        assert_eq!(stream.stream_id, 11);
        assert_eq!(consumer.started.load(std::sync::atomic::Ordering::SeqCst), 1);

        bus.reconcile_uplink(
            "dev",
            ConnectionId(5),
            &xa_backend::UplinkSnapshot {
                connection_generation: ConnectionId(5),
                revision: 2,
                active: None,
            },
        );
        assert!(bus
            .current_uplink_subscription("dev", ConnectionId(5))
            .is_none());
        assert_eq!(consumer.stopped.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn stale_empty_snapshot_does_not_delete_newly_started_stream() {
        let bus = Arc::new(AudioBus::new());
        let consumer = RecordingConsumer::new();
        bus.register_consumer(consumer.clone());
        bus.on_device_connected("dev", ConnectionId(5));

        // T1: Reconcile task observes empty snapshot at revision 0.
        let stale_empty = xa_backend::UplinkSnapshot {
            connection_generation: ConnectionId(5),
            revision: 0,
            active: None,
        };

        // T2: Realtime event registers stream generation 42 at revision 1.
        bus.on_uplink_start_with_revision(
            "dev",
            ConnectionId(5),
            1,
            42,
            11,
            16_000,
            1,
            "S16_LE".into(),
            0,
            None,
        );

        // T3: Stale empty snapshot arrives late and must be ignored.
        bus.reconcile_uplink("dev", ConnectionId(5), &stale_empty);

        // T4: Subsequent reconcile with revision 1 must keep stream 42 usable.
        let current_snapshot = xa_backend::UplinkSnapshot {
            connection_generation: ConnectionId(5),
            revision: 1,
            active: Some(xa_backend::UplinkStreamState {
                connection_generation: ConnectionId(5),
                stream_generation: 42,
                stream_id: 11,
                sample_rate: 16_000,
                channels: 1,
                format: "S16_LE".into(),
                s32_shift: 0,
                echo_reference: None,
            }),
        };
        bus.reconcile_uplink("dev", ConnectionId(5), &current_snapshot);

        let (stream, _) = bus
            .current_uplink_subscription("dev", ConnectionId(5))
            .expect("stream 42 must remain active");
        assert_eq!(stream.stream_generation, 42);
        assert_eq!(stream.stream_id, 11);
        assert_eq!(consumer.stopped.load(std::sync::atomic::Ordering::SeqCst), 0);

        // Audio frames for stream 42 must continue flowing to consumers.
        bus.submit_uplink_frame("dev", ConnectionId(5), 42, 11, vec![7, 0, 8, 0]);
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(1);
        loop {
            if !consumer.frames.lock().unwrap().is_empty() {
                break;
            }
            assert!(tokio::time::Instant::now() < deadline, "frame timed out");
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert_eq!(*consumer.frames.lock().unwrap(), vec![vec![7, 0, 8, 0]]);
    }

    #[tokio::test]
    async fn newer_revision_stop_clears_ghost_stream_after_dropped_events() {
        let bus = Arc::new(AudioBus::new());
        let consumer = RecordingConsumer::new();
        bus.register_consumer(consumer.clone());
        bus.on_device_connected("dev", ConnectionId(5));

        // Stream A starts at revision 1, generation 10.
        bus.on_uplink_start_with_revision(
            "dev",
            ConnectionId(5),
            1,
            10,
            100,
            16_000,
            1,
            "S16_LE".into(),
            0,
            None,
        );
        // Suppose Stop A (rev 2) and Start B (rev 3, gen 20, stream_id 101) were
        // dropped by broadcast lag, and Stop B (rev 4, gen 20, stream_id 101) arrives.
        bus.on_uplink_stop_with_revision("dev", ConnectionId(5), 4, 101, 20);
        // Authoritative snapshot at rev 4 (active: None) arrives next.
        bus.reconcile_uplink(
            "dev",
            ConnectionId(5),
            &xa_backend::UplinkSnapshot {
                connection_generation: ConnectionId(5),
                revision: 4,
                active: None,
            },
        );

        assert!(
            bus.current_uplink_subscription("dev", ConnectionId(5))
                .is_none(),
            "ghost stream A must be removed by newer-revision Stop B"
        );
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
            None,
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
            None,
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
            None,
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
            None,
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
            None,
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

    #[tokio::test]
    async fn echo_referenced_uplink_runs_server_aec3_before_consumers() {
        let bus = Arc::new(AudioBus::new());
        let consumer = RecordingConsumer::new();
        bus.register_consumer(consumer.clone());
        bus.on_device_connected("dev", ConnectionId(1));
        bus.on_uplink_start_with_generation(
            "dev",
            ConnectionId(1),
            1,
            42,
            16_000,
            2,
            "S16_LE".into(),
            0,
            Some(EchoReferenceSpec {
                mic_gain_db: 24,
                render_gain_db: 10,
            }),
        );

        let mut seed = 1u32;
        let mut delay = [0i16; 41];
        let mut energy = [0.0f64; 4];
        for chunk_idx in 0..200 {
            let mut reference = [0i16; 320];
            for sample in &mut reference {
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                *sample = (seed as i32 >> 19) as i16;
            }
            let mut mic = [0i16; 320];
            mic[..41].copy_from_slice(&delay);
            mic[41..].copy_from_slice(&reference[..279]);
            delay.copy_from_slice(&reference[279..]);
            for sample in &mut mic {
                *sample /= 4;
            }
            if chunk_idx >= 150 {
                for (i, sample) in mic.iter_mut().enumerate() {
                    let t = (320 * chunk_idx + i) as f32;
                    *sample += (500.0 * (0.17 * t).sin()) as i16;
                }
            }
            let mut interleaved = Vec::with_capacity(320 * 4);
            for (m, r) in mic.iter().zip(reference.iter()) {
                interleaved.extend_from_slice(&m.to_le_bytes());
                interleaved.extend_from_slice(&r.to_le_bytes());
            }
            let frame = bus
                .process_uplink_frame("dev", 42, &interleaved)
                .await
                .expect("AEC3 frame expected");
            assert_eq!(frame.format, AudioFormat::canonical_uplink());
            assert_eq!(frame.pcm.len(), 640);
            for b in frame.pcm.chunks_exact(2) {
                energy[chunk_idx / 50] += f64::from(i16::from_le_bytes([b[0], b[1]])).powi(2);
            }
        }
        let rms = energy.map(|e| (e / 16_000.0).sqrt());
        assert!(rms[2] < 100.0 && rms[3] > 1600.0, "unexpected bus AEC3 RMS: {rms:?}");
        assert_eq!(consumer.frames.lock().unwrap().len(), 200);
        bus.on_uplink_stop("dev", ConnectionId(1), 42);
    }

    #[tokio::test]
    async fn non_canonical_echo_reference_degrades_without_mixing_reference_channel() {
        let bus = Arc::new(AudioBus::new());
        let consumer = RecordingConsumer::new();
        bus.register_consumer(consumer.clone());
        bus.on_device_connected("dev", ConnectionId(1));

        // Non-canonical sample rate (48 kHz instead of 16 kHz): must not feed
        // linear resampling into AEC3, must extract only ch0 (never mixing ch1),
        // and must flag aec_degraded.
        bus.on_uplink_start_with_generation(
            "dev",
            ConnectionId(1),
            1,
            51,
            48_000,
            2,
            "S16_LE".into(),
            0,
            Some(EchoReferenceSpec {
                mic_gain_db: 0,
                render_gain_db: 0,
            }),
        );
        assert_eq!(
            consumer.degraded.load(std::sync::atomic::Ordering::SeqCst),
            1
        );
        assert!(matches!(
            bus.with_current_uplink("dev", ConnectionId(1), |c| c),
            CurrentUplink::Active {
                aec_degraded: true,
                ..
            }
        ));
        assert_eq!(
            bus.await_uplink_aec_ready(
                "dev",
                ConnectionId(1),
                Some(51),
                true,
                Duration::from_secs(1)
            )
            .await,
            AecReadiness::Degraded
        );

        let mut payload = Vec::new();
        for _ in 0..480 {
            payload.extend_from_slice(&120i16.to_le_bytes()); // ch0: mic
            payload.extend_from_slice(&28_000i16.to_le_bytes()); // ch1: loud reference
        }
        let frame = bus
            .process_uplink_frame("dev", 51, &payload)
            .await
            .expect("mic-only fallback frame expected");
        let sample = i16::from_le_bytes([frame.pcm[0], frame.pcm[1]]);
        assert!((sample - 120).abs() <= 1, "must not mix ch1: got {sample}");

        // Undecodable format with echo_reference: must drop frames completely.
        bus.on_uplink_start_with_generation(
            "dev",
            ConnectionId(1),
            2,
            52,
            16_000,
            2,
            "UNKNOWN_FMT".into(),
            0,
            Some(EchoReferenceSpec::default()),
        );
        assert_eq!(
            consumer.degraded.load(std::sync::atomic::Ordering::SeqCst),
            2
        );
        assert!(bus.process_uplink_frame("dev", 52, &payload).await.is_none());
    }

    #[tokio::test]
    async fn await_uplink_aec_ready_waits_for_delayed_worker_init_failure() {
        let bus = Arc::new(AudioBus::new());
        let consumer = RecordingConsumer::new();
        bus.register_consumer(consumer.clone());
        bus.on_device_connected("dev", ConnectionId(1));

        let spec = EchoReferenceSpec {
            mic_gain_db: 6,
            render_gain_db: 0,
        };
        let stream = AudioStreamKey {
            connection_generation: ConnectionId(1),
            stream_generation: 1,
            stream_id: 59,
        };
        bus.install_echo_cancel_worker_for_test(
            "dev",
            stream,
            spec,
            Aec3Worker::spawn_delayed_init_failure_for_test(
                Duration::from_millis(25),
                "delayed init error".into(),
            ),
            MAX_AEC_RESTARTS,
        );

        assert_eq!(
            bus.await_uplink_aec_ready(
                "dev",
                ConnectionId(1),
                Some(59),
                true,
                Duration::from_secs(1)
            )
            .await,
            AecReadiness::Degraded
        );
        assert_eq!(
            consumer.degraded.load(std::sync::atomic::Ordering::SeqCst),
            1
        );
        assert!(matches!(
            bus.with_current_uplink("dev", ConnectionId(1), |c| c),
            CurrentUplink::Active {
                aec_degraded: true,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn await_uplink_aec_ready_never_accepts_old_plain_stream_for_echo_ref() {
        let bus = Arc::new(AudioBus::new());
        bus.on_device_connected("dev", ConnectionId(1));
        bus.on_uplink_start_with_generation(
            "dev",
            ConnectionId(1),
            1,
            100,
            16_000,
            1,
            "S16_LE".into(),
            0,
            None,
        );

        assert_eq!(
            bus.await_uplink_aec_ready(
                "dev",
                ConnectionId(1),
                Some(100),
                true,
                Duration::from_millis(100)
            )
            .await,
            AecReadiness::Degraded
        );

        let bus_bg = bus.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(25)).await;
            bus_bg.on_uplink_start_with_generation(
                "dev",
                ConnectionId(1),
                2,
                101,
                16_000,
                2,
                "S16_LE".into(),
                0,
                Some(EchoReferenceSpec::default()),
            );
        });
        assert_eq!(
            bus.await_uplink_aec_ready(
                "dev",
                ConnectionId(1),
                Some(101),
                true,
                Duration::from_secs(1)
            )
            .await,
            AecReadiness::Ready
        );
    }

    #[tokio::test]
    async fn stopped_stream_high_water_rejects_stale_reordered_start() {
        let bus = Arc::new(AudioBus::new());
        bus.on_device_connected("dev", ConnectionId(1));
        bus.on_uplink_start_with_generation(
            "dev",
            ConnectionId(1),
            5,
            200,
            16_000,
            1,
            "S16_LE".into(),
            0,
            None,
        );
        bus.on_uplink_stop_with_generation("dev", ConnectionId(1), 200, 5);
        assert!(bus
            .current_uplink_subscription("dev", ConnectionId(1))
            .is_none());

        bus.on_uplink_start_with_generation(
            "dev",
            ConnectionId(1),
            4,
            199,
            16_000,
            1,
            "S16_LE".into(),
            0,
            None,
        );
        assert!(bus
            .current_uplink_subscription("dev", ConnectionId(1))
            .is_none());
    }

    #[tokio::test]
    async fn runtime_aec_init_failure_degrades_to_mic_only_and_notifies_consumers() {
        let bus = Arc::new(AudioBus::new());
        let consumer = RecordingConsumer::new();
        bus.register_consumer(consumer.clone());
        bus.on_device_connected("dev", ConnectionId(1));

        let spec = EchoReferenceSpec {
            mic_gain_db: 6,
            render_gain_db: 0,
        };
        let stream = AudioStreamKey {
            connection_generation: ConnectionId(1),
            stream_generation: 1,
            stream_id: 60,
        };
        bus.install_echo_cancel_worker_for_test(
            "dev",
            stream,
            spec,
            Aec3Worker::spawn_failing_for_test(AecWorkerError::InitFailed(
                "simulated init failure".into(),
            )),
            MAX_AEC_RESTARTS,
        );

        let mut payload = Vec::new();
        for _ in 0..160 {
            payload.extend_from_slice(&100i16.to_le_bytes()); // mic
            payload.extend_from_slice(&30_000i16.to_le_bytes()); // loud playback ref
        }
        let frame = bus
            .process_uplink_frame("dev", 60, &payload)
            .await
            .expect("degraded mic-only frame expected");
        let sample = i16::from_le_bytes([frame.pcm[0], frame.pcm[1]]);
        assert!(
            (sample - 200).abs() <= 2,
            "reference must never leak into mic-only fallback: got {sample}"
        );
        assert_eq!(
            consumer.degraded.load(std::sync::atomic::Ordering::SeqCst),
            1
        );
        assert!(matches!(
            bus.with_current_uplink("dev", ConnectionId(1), |c| c),
            CurrentUplink::Active {
                aec_degraded: true,
                ..
            }
        ));

        // Subsequent frames stay on MicOnlyFallback without re-notifying degraded.
        let frame2 = bus.process_uplink_frame("dev", 60, &payload).await.unwrap();
        assert_eq!(frame2.pcm.len(), 320);
        assert_eq!(
            consumer.degraded.load(std::sync::atomic::Ordering::SeqCst),
            1
        );
    }

    #[tokio::test]
    async fn runtime_aec_process_failure_respawns_once_before_degrading() {
        let bus = Arc::new(AudioBus::new());
        let consumer = RecordingConsumer::new();
        bus.register_consumer(consumer.clone());
        bus.on_device_connected("dev", ConnectionId(1));

        let spec = EchoReferenceSpec {
            mic_gain_db: 0,
            render_gain_db: 0,
        };
        let stream = AudioStreamKey {
            connection_generation: ConnectionId(1),
            stream_generation: 1,
            stream_id: 61,
        };
        bus.install_echo_cancel_worker_for_test(
            "dev",
            stream,
            spec,
            Aec3Worker::spawn_failing_for_test(AecWorkerError::ProcessFailed(
                "transient dsp error".into(),
            )),
            1,
        );

        let payload = vec![0u8; 160 * 4];
        // First failure respawns a real healthy AEC3 worker and succeeds without degrading.
        let frame = bus
            .process_uplink_frame("dev", 61, &payload)
            .await
            .expect("respawned AEC3 worker should produce frame");
        assert_eq!(frame.pcm.len(), 320);
        assert_eq!(
            consumer.degraded.load(std::sync::atomic::Ordering::SeqCst),
            0
        );
        assert!(matches!(
            bus.with_current_uplink("dev", ConnectionId(1), |c| c),
            CurrentUplink::Active {
                aec_degraded: false,
                ..
            }
        ));

        // Inject a second ProcessFailed after restart budget is exhausted -> must degrade.
        {
            let mut formats = bus.formats.write().unwrap();
            let fmt = formats.get_mut("dev").unwrap();
            if let UplinkProcessingMode::EchoCancel {
                worker,
                restarts_remaining,
                ..
            } = &mut fmt.mode
            {
                assert_eq!(*restarts_remaining, 0);
                *worker = Aec3Worker::spawn_failing_for_test(AecWorkerError::ProcessFailed(
                    "second failure".into(),
                ));
            } else {
                panic!("expected EchoCancel mode after successful respawn");
            }
        }
        let frame2 = bus
            .process_uplink_frame("dev", 61, &payload)
            .await
            .expect("exhausted restart budget should degrade to mic-only");
        assert_eq!(frame2.pcm.len(), 320);
        assert_eq!(
            consumer.degraded.load(std::sync::atomic::Ordering::SeqCst),
            1
        );
        assert!(matches!(
            bus.with_current_uplink("dev", ConnectionId(1), |c| c),
            CurrentUplink::Active {
                aec_degraded: true,
                ..
            }
        ));
    }
}
