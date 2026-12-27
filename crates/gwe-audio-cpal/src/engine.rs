//! `cpal`-backed audio engine: device selection, output stream, callback stats and
//! graceful fallback to the device-less null engine.

use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, SampleFormat, SizedSample, StreamConfig};
use gwe_audio::{
    AudioCommand, AudioEngine, AudioError, AudioEvent, BackendKind, CallbackStats,
    CallbackStatsSnapshot, Capabilities, DecodedAudio, DeviceInfo, ListenerPose, MixerConfig,
    NullAudioEngine, NullConfig, SoundId, VoiceBank, VoiceDesc, VoiceId,
};

/// Configuration of [`CpalAudio`].
#[derive(Clone, Debug, PartialEq)]
pub struct AudioConfig {
    /// Maximum number of simultaneously active voices.
    pub max_voices: usize,
    /// Initial master volume multiplier.
    pub master_volume: f32,
    /// Skip the output device and use the device-less null backend.
    pub force_null: bool,
    /// Pick an output device whose name contains this substring instead of the default one.
    pub device_name: Option<String>,
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            max_voices: 32,
            master_volume: 1.0,
            force_null: false,
            device_name: None,
        }
    }
}

/// Output engine: a `cpal` device when available, otherwise the null fallback.
///
/// The handle is `Send + Sync`; all audio work happens on the audio thread
/// (`cpal`'s data callback or the null engine thread), which exclusively owns the
/// mixer ([`VoiceBank`]). Game threads only enqueue [`AudioCommand`] values.
pub struct CpalAudio {
    backend: Backend,
    caps: Capabilities,
}

enum Backend {
    Device(DeviceBackend),
    Null(NullAudioEngine),
}

impl CpalAudio {
    /// Starts the engine: opens the default output device and its default stream
    /// configuration. If no device or stream is available, falls back to the
    /// real-time null backend and logs a warning — this never fails because of a
    /// missing audio device.
    pub fn start(config: AudioConfig) -> Result<Self, AudioError> {
        let caps = Capabilities {
            max_voices: config.max_voices,
            spatial: true,
            resampling: true,
        };
        if config.force_null {
            log::info!("gwe-audio-cpal: null backend forced by configuration");
            let null = NullAudioEngine::start(null_config(&config))?;
            return Ok(Self {
                backend: Backend::Null(null),
                caps,
            });
        }
        match DeviceBackend::start(&config) {
            Ok(device) => {
                log::info!(
                    "gwe-audio-cpal: output device `{}` at {} Hz, {} ch (max voices {})",
                    device.info.name,
                    device.info.sample_rate,
                    device.info.channels,
                    config.max_voices
                );
                Ok(Self {
                    backend: Backend::Device(device),
                    caps,
                })
            }
            Err(err) => {
                log::warn!(
                    "gwe-audio-cpal: cannot open output device ({err}); falling back to the null backend"
                );
                let null = NullAudioEngine::start(null_config(&config))?;
                Ok(Self {
                    backend: Backend::Null(null),
                    caps,
                })
            }
        }
    }

    /// Information about the actual output device (or the null fallback).
    pub fn device_info(&self) -> &DeviceInfo {
        match &self.backend {
            Backend::Device(device) => &device.info,
            Backend::Null(null) => null.device_info(),
        }
    }

    /// Feature set of the running backend.
    pub fn capabilities(&self) -> &Capabilities {
        &self.caps
    }

    /// True when the null fallback is running instead of a real output device.
    pub fn is_fallback(&self) -> bool {
        matches!(self.backend, Backend::Null(_))
    }

    /// Kind of the running backend.
    pub fn backend_kind(&self) -> BackendKind {
        self.device_info().backend
    }

    /// Snapshot of audio callback timing counters.
    pub fn stats(&self) -> CallbackStatsSnapshot {
        match &self.backend {
            Backend::Device(device) => device.stats.snapshot(),
            Backend::Null(null) => null.stats(),
        }
    }

    /// Hands decoded PCM to the engine under `sound`. Cheap: the buffer is shared.
    pub fn submit_sound(&self, sound: SoundId, audio: Arc<DecodedAudio>) -> Result<(), AudioError> {
        self.send_command(AudioCommand::RegisterSound { sound, audio })
    }

    /// Forgets a registered sound (playing voices are not affected).
    pub fn unregister_sound(&self, sound: SoundId) -> Result<(), AudioError> {
        self.send_command(AudioCommand::UnregisterSound { sound })
    }

    /// Enqueues a command for the audio thread. Never blocks.
    pub fn send_command(&self, command: AudioCommand) -> Result<(), AudioError> {
        match &self.backend {
            Backend::Device(device) => device.send_command(command),
            Backend::Null(null) => null.send_command(command),
        }
    }

    /// Starts a voice (convenience for [`AudioCommand::PlayVoice`]).
    pub fn play(&self, desc: VoiceDesc) -> Result<(), AudioError> {
        self.send_command(AudioCommand::PlayVoice(desc))
    }

    /// Stops a single voice.
    pub fn stop(&self, voice: VoiceId) -> Result<(), AudioError> {
        self.send_command(AudioCommand::StopVoice(voice))
    }

    /// Stops all voices.
    pub fn stop_all(&self) -> Result<(), AudioError> {
        self.send_command(AudioCommand::StopAll)
    }

    /// Moves the listener.
    pub fn set_listener(&self, pose: ListenerPose) -> Result<(), AudioError> {
        self.send_command(AudioCommand::SetListener(pose))
    }

    /// Sets the master volume multiplier.
    pub fn set_master_volume(&self, volume: f32) -> Result<(), AudioError> {
        self.send_command(AudioCommand::SetMasterVolume(volume))
    }

    /// Returns the next pending event (voice finished / rejected), if any.
    pub fn poll_event(&self) -> Option<AudioEvent> {
        match &self.backend {
            Backend::Device(device) => device.poll_event(),
            Backend::Null(null) => null.poll_event(),
        }
    }

    /// Stops the audio thread and releases the device. Idempotent.
    pub fn shutdown(&self) {
        match &self.backend {
            Backend::Device(device) => device.shutdown(),
            Backend::Null(null) => null.shutdown(),
        }
    }
}

impl AudioEngine for CpalAudio {
    fn device_info(&self) -> &DeviceInfo {
        CpalAudio::device_info(self)
    }

    fn capabilities(&self) -> &Capabilities {
        &self.caps
    }

    fn submit_sound(&self, sound: SoundId, audio: Arc<DecodedAudio>) -> Result<(), AudioError> {
        CpalAudio::submit_sound(self, sound, audio)
    }

    fn unregister_sound(&self, sound: SoundId) -> Result<(), AudioError> {
        CpalAudio::unregister_sound(self, sound)
    }

    fn send_command(&self, command: AudioCommand) -> Result<(), AudioError> {
        CpalAudio::send_command(self, command)
    }

    fn poll_event(&self) -> Option<AudioEvent> {
        CpalAudio::poll_event(self)
    }

    fn stats(&self) -> CallbackStatsSnapshot {
        CpalAudio::stats(self)
    }

    fn shutdown(&self) {
        CpalAudio::shutdown(self);
    }
}

impl Drop for CpalAudio {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn null_config(config: &AudioConfig) -> NullConfig {
    NullConfig {
        sample_rate: 48_000,
        channels: 2,
        max_voices: config.max_voices,
        master_volume: config.master_volume,
        tick_interval: Duration::from_millis(10),
    }
}

/// A real output device opened on its own owner thread.
struct DeviceBackend {
    info: DeviceInfo,
    tx: Sender<AudioCommand>,
    events: Mutex<Receiver<AudioEvent>>,
    stats: Arc<CallbackStats>,
    stop_tx: Sender<()>,
    join: Mutex<Option<JoinHandle<()>>>,
}

impl DeviceBackend {
    fn start(config: &AudioConfig) -> Result<Self, AudioError> {
        let (cmd_tx, cmd_rx) = mpsc::channel::<AudioCommand>();
        let (ev_tx, ev_rx) = mpsc::channel::<AudioEvent>();
        let (stop_tx, stop_rx) = mpsc::channel::<()>();
        let (ready_tx, ready_rx) = mpsc::channel::<Result<DeviceInfo, AudioError>>();
        let stats = Arc::new(CallbackStats::new());

        let thread_config = config.clone();
        let thread_stats = Arc::clone(&stats);
        let join = thread::Builder::new()
            .name("gwe-audio-out".to_owned())
            .spawn(move || {
                let stream = {
                    let _z = gwe_profiler::tracy_zone!("worker/audio/open");
                    open_output_stream(&thread_config, cmd_rx, ev_tx, thread_stats)
                };
                match stream {
                    Ok((stream, info)) => {
                        let _ = ready_tx.send(Ok(info));
                        // Keep the stream alive until shutdown is requested.
                        let _ = stop_rx.recv();
                        drop(stream);
                    }
                    Err(err) => {
                        let _ = ready_tx.send(Err(err));
                    }
                }
            })
            .map_err(|e| AudioError::Stream(format!("failed to spawn audio owner thread: {e}")))?;

        let _z = gwe_profiler::tracy_zone!("audio/wait_init");
        match ready_rx.recv() {
            Ok(Ok(info)) => Ok(Self {
                info,
                tx: cmd_tx,
                events: Mutex::new(ev_rx),
                stats,
                stop_tx,
                join: Mutex::new(Some(join)),
            }),
            Ok(Err(err)) => {
                let _ = join.join();
                Err(err)
            }
            Err(_) => {
                let _ = join.join();
                Err(AudioError::Stream(
                    "audio owner thread exited before reporting".to_owned(),
                ))
            }
        }
    }

    fn send_command(&self, command: AudioCommand) -> Result<(), AudioError> {
        self.tx.send(command).map_err(|_| AudioError::Shutdown)
    }

    fn poll_event(&self) -> Option<AudioEvent> {
        let events = self.events.lock().unwrap_or_else(|e| e.into_inner());
        events.try_recv().ok()
    }

    fn shutdown(&self) {
        let handle = {
            let mut join = self.join.lock().unwrap_or_else(|e| e.into_inner());
            join.take()
        };
        if let Some(handle) = handle {
            let _ = self.stop_tx.send(());
            let _ = handle.join();
        }
    }
}

/// Owns everything the output callback needs. Lives on the audio thread only.
struct CallbackState {
    bank: VoiceBank,
    cmd_rx: Receiver<AudioCommand>,
    ev_tx: Sender<AudioEvent>,
    stats: Arc<CallbackStats>,
    sample_rate: u32,
    channels: u16,
    scratch: Vec<f32>,
}

impl CallbackState {
    fn new(
        mixer_config: MixerConfig,
        cmd_rx: Receiver<AudioCommand>,
        ev_tx: Sender<AudioEvent>,
        stats: Arc<CallbackStats>,
    ) -> Self {
        let scratch = vec![0.0f32; 4096];
        Self {
            sample_rate: mixer_config.sample_rate,
            channels: mixer_config.channels.max(1),
            bank: VoiceBank::new(mixer_config),
            cmd_rx,
            ev_tx,
            stats,
            scratch,
        }
    }

    /// Renders one device buffer: drains the command queue with `try_recv`
    /// (never blocks), mixes, converts to the device sample type and records timing.
    fn process<T>(&mut self, data: &mut [T])
    where
        T: SizedSample + FromSample<f32>,
    {
        let _z = gwe_profiler::tracy_zone!("worker/audio/callback");
        let started = Instant::now();
        while let Ok(command) = self.cmd_rx.try_recv() {
            self.bank.apply(command);
        }
        if self.scratch.len() < data.len() {
            self.scratch.resize(data.len(), 0.0);
        }
        let scratch = &mut self.scratch[..data.len()];
        self.bank.render(scratch);
        for (dst, src) in data.iter_mut().zip(scratch.iter()) {
            *dst = T::from_sample(*src);
        }
        let frames = data.len() / self.channels as usize;
        let buffer_duration =
            Duration::from_secs_f64(frames as f64 / self.sample_rate.max(1) as f64);
        self.stats.record(frames, started.elapsed(), buffer_duration);
        while let Some(event) = self.bank.pop_event() {
            let _ = self.ev_tx.send(event);
        }
    }
}

fn open_output_stream(
    config: &AudioConfig,
    cmd_rx: Receiver<AudioCommand>,
    ev_tx: Sender<AudioEvent>,
    stats: Arc<CallbackStats>,
) -> Result<(cpal::Stream, DeviceInfo), AudioError> {
    let host = cpal::default_host();
    let device = select_output_device(&host, config.device_name.as_deref())?;
    let device_name = device
        .description()
        .map(|d| d.name().to_owned())
        .unwrap_or_else(|_| device.to_string());

    let default_config = device.default_output_config().map_err(|e| {
        AudioError::DeviceUnavailable(format!("default output config unavailable: {e}"))
    })?;
    let sample_format = default_config.sample_format();
    let stream_config: StreamConfig = default_config.config();
    let sample_rate = stream_config.sample_rate;
    let channels = stream_config.channels;

    let mixer_config = MixerConfig {
        sample_rate,
        channels,
        max_voices: config.max_voices,
        master_volume: config.master_volume,
    };
    let state = CallbackState::new(mixer_config, cmd_rx, ev_tx, stats);

    let stream = match sample_format {
        SampleFormat::F32 => build_stream::<f32>(&device, stream_config, state),
        SampleFormat::F64 => build_stream::<f64>(&device, stream_config, state),
        SampleFormat::I16 => build_stream::<i16>(&device, stream_config, state),
        SampleFormat::U16 => build_stream::<u16>(&device, stream_config, state),
        SampleFormat::I32 => build_stream::<i32>(&device, stream_config, state),
        SampleFormat::U32 => build_stream::<u32>(&device, stream_config, state),
        SampleFormat::I8 => build_stream::<i8>(&device, stream_config, state),
        SampleFormat::U8 => build_stream::<u8>(&device, stream_config, state),
        SampleFormat::I64 => build_stream::<i64>(&device, stream_config, state),
        SampleFormat::U64 => build_stream::<u64>(&device, stream_config, state),
        other => {
            return Err(AudioError::DeviceUnavailable(format!(
                "unsupported output sample format: {other}"
            )))
        }
    }
    .map_err(|e| AudioError::DeviceUnavailable(format!("failed to build output stream: {e}")))?;

    stream
        .play()
        .map_err(|e| AudioError::Stream(format!("failed to start output stream: {e}")))?;

    let info = DeviceInfo {
        name: device_name,
        sample_rate,
        channels,
        backend: BackendKind::Cpal,
    };
    Ok((stream, info))
}

fn select_output_device(
    host: &cpal::Host,
    wanted: Option<&str>,
) -> Result<cpal::Device, AudioError> {
    match wanted {
        Some(name) => {
            let mut devices = host
                .output_devices()
                .map_err(|e| AudioError::DeviceUnavailable(format!("enumerate devices: {e}")))?;
            devices
                .find(|device| device_name_of(device).contains(name))
                .ok_or_else(|| {
                    AudioError::DeviceUnavailable(format!("output device `{name}` not found"))
                })
        }
        None => host
            .default_output_device()
            .ok_or_else(|| AudioError::DeviceUnavailable("no default output device".to_owned())),
    }
}

fn device_name_of(device: &cpal::Device) -> String {
    device
        .description()
        .map(|d| d.name().to_owned())
        .unwrap_or_else(|_| device.to_string())
}

fn build_stream<T>(
    device: &cpal::Device,
    stream_config: StreamConfig,
    state: CallbackState,
) -> Result<cpal::Stream, cpal::Error>
where
    T: SizedSample + FromSample<f32> + Send + 'static,
{
    let mut state = state;
    let error_callback = |err: cpal::Error| {
        log::error!("gwe-audio-cpal: output stream error: {err}");
    };
    device.build_output_stream::<T, _, _>(
        stream_config,
        move |data: &mut [T], _info| state.process(data),
        error_callback,
        None,
    )
}
