//! Server-side WebRTC AEC3 echo cancellation for uplink audio streams that carry
//! a hardware-synchronized microphone + playback reference channel pair.
//!
//! `aec3::pipelines::linear::LinearPipeline` is `!Send` (thread-local DSP graph),
//! so each active echo-referenced uplink stream owns a lightweight dedicated
//! worker thread that runs sequentially in frame order and exits automatically
//! when the stream stops or disconnects.

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use anyhow::Result;
use tokio::sync::{mpsc, oneshot, watch};
use tracing::error;
use xa_agent_protocol::EchoReferenceSpec;

const BLOCK_SAMPLES: usize = 160; // 10 ms at 16 kHz
const WORKER_QUEUE_CAP: usize = 16;
const PROCESS_TIMEOUT: Duration = Duration::from_millis(500);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AecWorkerError {
    /// Initializing the AEC3 DSP graph failed on worker startup; respawning
    /// with the same parameters is unlikely to succeed.
    InitFailed(String),
    /// A runtime DSP step failed or the worker thread exited unexpectedly.
    ProcessFailed(String),
}

impl std::fmt::Display for AecWorkerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InitFailed(msg) => write!(f, "AEC3 initialization failed: {msg}"),
            Self::ProcessFailed(msg) => write!(f, "AEC3 processing failed: {msg}"),
        }
    }
}

struct Aec3Processor {
    pipeline: aec3::pipelines::linear::LinearPipeline,
    mic: [f32; BLOCK_SAMPLES],
    reference: [f32; BLOCK_SAMPLES],
    used: usize,
    mic_gain: f32,
}

impl Aec3Processor {
    fn new(spec: EchoReferenceSpec) -> Result<Self> {
        let format = aec3::nodes::audio::AudioFormat::ten_ms(16_000, 1);
        let mut config = aec3::api::config::EchoCanceller3Config::default();
        // Mic and reference come from the same hardware capture frame, so
        // acoustic delay is within the first 64-sample block even at startup.
        config.delay.default_delay = 0;
        config.transparent_mode.enabled = false;
        let render_gain_db = f32::from(spec.render_gain_db.clamp(-24, 48));
        config.render_levels.render_power_gain_db = render_gain_db;
        let pipeline = aec3::pipelines::linear::builder(format, format)
            .aec3_config(config)
            .enable_gain_controller2(false)
            .enable_noise_suppression(false)
            .enable_post_filter(false)
            .build()?;
        let mic_gain_db = f32::from(spec.mic_gain_db.clamp(-24, 48));
        let mic_gain = 10.0f32.powf(mic_gain_db / 20.0);
        Ok(Self {
            pipeline,
            mic: [0.0; BLOCK_SAMPLES],
            reference: [0.0; BLOCK_SAMPLES],
            used: 0,
            mic_gain,
        })
    }

    fn process_pair(&mut self, mic: &[f32], reference: &[f32]) -> Result<Vec<u8>> {
        let len = mic.len().min(reference.len());
        let mut out_pcm = Vec::with_capacity(((self.used + len) / BLOCK_SAMPLES) * BLOCK_SAMPLES * 2);
        for (&m, &r) in mic[..len].iter().zip(&reference[..len]) {
            self.mic[self.used] = m;
            self.reference[self.used] = r;
            self.used += 1;
            if self.used == BLOCK_SAMPLES {
                self.used = 0;
                self.pipeline.handle_render_frame(&self.reference)?;
                let mut cleaned = [0.0f32; BLOCK_SAMPLES];
                if self.pipeline.process_capture_frame(&self.mic, &mut cleaned)? {
                    for sample in cleaned {
                        let scaled = (sample * self.mic_gain * 32768.0).clamp(-32768.0, 32767.0) as i16;
                        out_pcm.extend_from_slice(&scaled.to_le_bytes());
                    }
                }
            }
        }
        Ok(out_pcm)
    }
}

struct Aec3Job {
    mic: Vec<f32>,
    reference: Vec<f32>,
    reply: oneshot::Sender<Result<Vec<u8>, AecWorkerError>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum AecWorkerReady {
    Pending,
    Ready,
    Failed(String),
}

#[derive(Clone)]
pub struct Aec3Worker {
    tx: mpsc::Sender<Aec3Job>,
    init_error: Arc<OnceLock<String>>,
    ready_rx: watch::Receiver<AecWorkerReady>,
}

impl Aec3Worker {
    /// Spawns a dedicated worker thread for one echo-referenced uplink stream.
    ///
    /// DSP graph construction runs on the worker thread itself so callers on
    /// the Tokio runtime never block waiting for AEC3 initialization. Callers
    /// that must confirm AEC3 availability before advertising full-duplex
    /// (such as session startup) await [`Self::wait_ready`].
    pub fn spawn(spec: EchoReferenceSpec) -> Result<Self> {
        let (tx, mut rx) = mpsc::channel::<Aec3Job>(WORKER_QUEUE_CAP);
        let init_error = Arc::new(OnceLock::new());
        let init_error_worker = init_error.clone();
        let (ready_tx, ready_rx) = watch::channel(AecWorkerReady::Pending);
        std::thread::Builder::new()
            .name("xa-aec3".to_string())
            .spawn(move || {
                let mut processor = match Aec3Processor::new(spec) {
                    Ok(p) => {
                        let _ = ready_tx.send(AecWorkerReady::Ready);
                        p
                    }
                    Err(err) => {
                        let message = err.to_string();
                        error!(error = %message, ?spec, "server AEC3 initialization failed");
                        let _ = init_error_worker.set(message.clone());
                        let _ = ready_tx.send(AecWorkerReady::Failed(message.clone()));
                        rx.close();
                        while let Some(job) = rx.blocking_recv() {
                            let _ = job
                                .reply
                                .send(Err(AecWorkerError::InitFailed(message.clone())));
                        }
                        return;
                    }
                };
                while let Some(job) = rx.blocking_recv() {
                    match processor.process_pair(&job.mic, &job.reference) {
                        Ok(pcm) => {
                            let _ = job.reply.send(Ok(pcm));
                        }
                        Err(err) => {
                            let message = err.to_string();
                            error!(error = %message, "server AEC3 processing failed; exiting worker");
                            let _ = job
                                .reply
                                .send(Err(AecWorkerError::ProcessFailed(message)));
                            break;
                        }
                    }
                }
            })?;
        Ok(Self {
            tx,
            init_error,
            ready_rx,
        })
    }

    /// Waits asynchronously until the worker thread finishes building the AEC3
    /// DSP graph or reports initialization failure.
    pub async fn wait_ready(&self) -> Result<(), AecWorkerError> {
        let mut rx = self.ready_rx.clone();
        loop {
            let state = rx.borrow_and_update().clone();
            match state {
                AecWorkerReady::Ready => return Ok(()),
                AecWorkerReady::Failed(message) => {
                    return Err(AecWorkerError::InitFailed(message));
                }
                AecWorkerReady::Pending => {
                    if rx.changed().await.is_err() {
                        return Err(self.closed_error());
                    }
                }
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn spawn_failing_for_test(error: AecWorkerError) -> Self {
        let (tx, mut rx) = mpsc::channel::<Aec3Job>(WORKER_QUEUE_CAP);
        let init_error = Arc::new(OnceLock::new());
        let initial_ready = match &error {
            AecWorkerError::InitFailed(msg) => {
                let _ = init_error.set(msg.clone());
                AecWorkerReady::Failed(msg.clone())
            }
            AecWorkerError::ProcessFailed(_) => AecWorkerReady::Ready,
        };
        let (_ready_tx, ready_rx) = watch::channel(initial_ready);
        std::thread::Builder::new()
            .name("xa-aec3-test-fail".to_string())
            .spawn(move || {
                let _keep_tx = _ready_tx;
                if let Some(job) = rx.blocking_recv() {
                    let _ = job.reply.send(Err(error));
                }
            })
            .expect("spawn test failing AEC3 worker");
        Self {
            tx,
            init_error,
            ready_rx,
        }
    }

    #[cfg(test)]
    pub(crate) fn spawn_delayed_init_failure_for_test(
        delay: std::time::Duration,
        message: String,
    ) -> Self {
        let (tx, mut rx) = mpsc::channel::<Aec3Job>(WORKER_QUEUE_CAP);
        let init_error = Arc::new(OnceLock::new());
        let init_error_worker = init_error.clone();
        let (ready_tx, ready_rx) = watch::channel(AecWorkerReady::Pending);
        std::thread::Builder::new()
            .name("xa-aec3-test-delayed-fail".to_string())
            .spawn(move || {
                std::thread::sleep(delay);
                let _ = init_error_worker.set(message.clone());
                let _ = ready_tx.send(AecWorkerReady::Failed(message.clone()));
                rx.close();
                while let Some(job) = rx.blocking_recv() {
                    let _ = job
                        .reply
                        .send(Err(AecWorkerError::InitFailed(message.clone())));
                }
            })
            .expect("spawn test delayed failing AEC3 worker");
        Self {
            tx,
            init_error,
            ready_rx,
        }
    }

    #[cfg(test)]
    pub(crate) fn spawn_stalled_for_test(release: Arc<std::sync::atomic::AtomicBool>) -> Self {
        let (tx, mut rx) = mpsc::channel::<Aec3Job>(WORKER_QUEUE_CAP);
        let init_error = Arc::new(OnceLock::new());
        let (_ready_tx, ready_rx) = watch::channel(AecWorkerReady::Ready);
        std::thread::Builder::new()
            .name("xa-aec3-test-stall".to_string())
            .spawn(move || {
                let _keep_tx = _ready_tx;
                if let Some(_job) = rx.blocking_recv() {
                    while !release.load(std::sync::atomic::Ordering::Acquire) {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                }
            })
            .expect("spawn test stalled AEC3 worker");
        Self {
            tx,
            init_error,
            ready_rx,
        }
    }

    pub async fn process(
        &self,
        mic: Vec<f32>,
        reference: Vec<f32>,
    ) -> Result<Vec<u8>, AecWorkerError> {
        self.process_with_timeout(mic, reference, PROCESS_TIMEOUT)
            .await
    }

    pub(crate) async fn process_with_timeout(
        &self,
        mic: Vec<f32>,
        reference: Vec<f32>,
        timeout: Duration,
    ) -> Result<Vec<u8>, AecWorkerError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        match tokio::time::timeout(
            timeout,
            self.tx.send(Aec3Job {
                mic,
                reference,
                reply: reply_tx,
            }),
        )
        .await
        {
            Ok(Ok(())) => {}
            Ok(Err(_)) => return Err(self.closed_error()),
            Err(_) => {
                return Err(AecWorkerError::ProcessFailed(format!(
                    "AEC3 worker enqueue timed out after {}ms",
                    timeout.as_millis()
                )));
            }
        }
        match tokio::time::timeout(timeout, reply_rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(self.closed_error()),
            Err(_) => Err(AecWorkerError::ProcessFailed(format!(
                "AEC3 worker processing timed out after {}ms",
                timeout.as_millis()
            ))),
        }
    }

    fn closed_error(&self) -> AecWorkerError {
        if let Some(message) = self.init_error.get() {
            AecWorkerError::InitFailed(message.clone())
        } else {
            AecWorkerError::ProcessFailed("AEC3 worker thread exited unexpectedly".to_string())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lx06_spec() -> EchoReferenceSpec {
        EchoReferenceSpec {
            mic_gain_db: 24,
            render_gain_db: 10,
        }
    }

    #[test]
    fn preserves_sample_count_across_chunk_boundaries() {
        let mut processor = Aec3Processor::new(lx06_spec()).unwrap();
        let mic = vec![0.0f32; 128];
        let reference = vec![0.0f32; 128];
        let mut total_bytes = 0usize;
        // 5 * 128 = 640 samples = 4 * 160-sample blocks = 1280 bytes
        for _ in 0..5 {
            total_bytes += processor.process_pair(&mic, &reference).unwrap().len();
        }
        assert_eq!(total_bytes, 640 * 2);
    }

    #[test]
    fn suppresses_delayed_echo_and_preserves_double_talk() {
        let mut processor = Aec3Processor::new(lx06_spec()).unwrap();
        let mut seed = 1u32;
        let mut delay = [0.0f32; 41];
        let mut energy = [0.0f64; 4];
        // 4 seconds in 20 ms (320-sample) chunks: 0..3s echo only, 3..4s double-talk.
        for chunk_idx in 0..200 {
            let mut reference = [0.0f32; 320];
            for sample in &mut reference {
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                *sample = ((seed as i32 >> 19) as f32) / 32768.0;
            }
            let mut mic = [0.0f32; 320];
            mic[..41].copy_from_slice(&delay);
            mic[41..].copy_from_slice(&reference[..279]);
            delay.copy_from_slice(&reference[279..]);
            for sample in &mut mic {
                *sample *= 0.25;
            }
            if chunk_idx >= 150 {
                for (i, sample) in mic.iter_mut().enumerate() {
                    let t = (320 * chunk_idx + i) as f32;
                    *sample += (500.0 / 32768.0) * (0.17 * t).sin();
                }
            }
            let pcm = processor.process_pair(&mic, &reference).unwrap();
            assert_eq!(pcm.len(), 640);
            for b in pcm.chunks_exact(2) {
                energy[chunk_idx / 50] += f64::from(i16::from_le_bytes([b[0], b[1]])).powi(2);
            }
        }
        let rms = energy.map(|e| (e / 16_000.0).sqrt());
        assert!(rms[2] < 100.0 && rms[3] > 1600.0, "unexpected RMS: {rms:?}");
    }

    #[tokio::test]
    async fn worker_processes_frames_asynchronously() {
        let worker = Aec3Worker::spawn(lx06_spec()).unwrap();
        worker.wait_ready().await.expect("worker must become ready");
        let pcm = worker
            .process(vec![0.0; 320], vec![0.0; 320])
            .await
            .expect("worker must return PCM");
        assert_eq!(pcm.len(), 640);
    }

    #[tokio::test]
    async fn wait_ready_reports_delayed_init_failure() {
        let worker = Aec3Worker::spawn_delayed_init_failure_for_test(
            std::time::Duration::from_millis(20),
            "delayed dsp init failure".into(),
        );
        assert_eq!(
            worker.wait_ready().await,
            Err(AecWorkerError::InitFailed(
                "delayed dsp init failure".into()
            ))
        );
    }

    #[tokio::test]
    async fn stalled_worker_returns_timeout_error_within_bound() {
        let release = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let worker = Aec3Worker::spawn_stalled_for_test(release.clone());
        let err = worker
            .process_with_timeout(vec![0.0; 160], vec![0.0; 160], Duration::from_millis(40))
            .await
            .unwrap_err();
        release.store(true, std::sync::atomic::Ordering::Release);
        assert!(
            matches!(err, AecWorkerError::ProcessFailed(ref msg) if msg.contains("timed out")),
            "unexpected error: {err:?}"
        );
    }

    #[tokio::test]
    async fn failing_worker_distinguishes_init_and_process_errors() {
        let init_worker =
            Aec3Worker::spawn_failing_for_test(AecWorkerError::InitFailed("bad cfg".into()));
        let first = init_worker.process(vec![0.0; 160], vec![0.0; 160]).await;
        assert_eq!(first, Err(AecWorkerError::InitFailed("bad cfg".into())));
        let second = init_worker.process(vec![0.0; 160], vec![0.0; 160]).await;
        assert_eq!(second, Err(AecWorkerError::InitFailed("bad cfg".into())));

        let proc_worker =
            Aec3Worker::spawn_failing_for_test(AecWorkerError::ProcessFailed("boom".into()));
        let first = proc_worker.process(vec![0.0; 160], vec![0.0; 160]).await;
        assert_eq!(first, Err(AecWorkerError::ProcessFailed("boom".into())));
        let second = proc_worker.process(vec![0.0; 160], vec![0.0; 160]).await;
        assert!(matches!(second, Err(AecWorkerError::ProcessFailed(_))));
    }
}
