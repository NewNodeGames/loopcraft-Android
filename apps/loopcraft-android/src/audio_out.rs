//! Android AAudio output via `cpal` (API 26+).
//!
//! Keeps the same lock-free audio-callback discipline as the desktop app: the callback never
//! allocates or waits on the interface thread (`Callback::fill` fades to silence if the renderer
//! lock is momentarily held). On Android lifecycle pause or audio-focus loss, `pause()` releases
//! or pauses the stream cleanly and `resume()` brings it back up without restarting the app.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, SizedSample};
use loopcraft_audio::{Callback, Renderer};
use loopcraft_engine::prefs::Prefs;
use loopcraft_ui_egui::{AudioSettingsHost, Latency};

/// Fixed AAudio callback size used when LoopCraft's buffer size is left at "System default" (`0`).
/// Pinning a fixed callback size stops `cpal`'s AAudio dynamic burst mode from varying `num_frames`
/// every callback and inflating `Peak load` on short bursts (users can still override in Settings).
const DEFAULT_ANDROID_BUFFER_FRAMES: u32 = 512;

/// Non-fatal stream errors that cpal recovers from automatically; tearing down the stream on an
/// underrun resets AAudio's buffer tuning and cuts off sounding notes (mirrors desktop `audio_out`).
fn ends_stream(kind: cpal::ErrorKind) -> bool {
    !matches!(kind, cpal::ErrorKind::Xrun | cpal::ErrorKind::RealtimeDenied | cpal::ErrorKind::DeviceChanged)
}

#[derive(Clone, Default, PartialEq, Eq)]
struct Request {
    buffer: u32,
    rate: u32,
}

#[derive(Default)]
struct Signals {
    block: AtomicU32,
    failed: AtomicBool,
    live: AtomicBool,
}

struct ActiveStream {
    _stream: cpal::Stream,
    description: String,
    rate: u32,
    signals: Arc<Signals>,
}

/// Shared lifecycle flag toggled by Android `onPause`/`onResume` and audio focus changes.
#[derive(Clone, Default)]
pub struct AudioLifecycle {
    paused_by_lifecycle: Arc<AtomicBool>,
    paused_by_focus: Arc<AtomicBool>,
    dirty: Arc<AtomicBool>,
}

impl AudioLifecycle {
    pub fn set_lifecycle_paused(&self, paused: bool) {
        if self.paused_by_lifecycle.swap(paused, Ordering::AcqRel) != paused {
            self.dirty.store(true, Ordering::Release);
        }
    }

    pub fn set_focus_paused(&self, paused: bool) {
        if self.paused_by_focus.swap(paused, Ordering::AcqRel) != paused {
            self.dirty.store(true, Ordering::Release);
        }
    }

    pub fn should_pause(&self) -> bool {
        self.paused_by_lifecycle.load(Ordering::Acquire) || self.paused_by_focus.load(Ordering::Acquire)
    }

    pub fn take_changed(&self) -> bool {
        self.dirty.swap(false, Ordering::AcqRel)
    }
}

/// Android `AudioSettingsHost` backed by `cpal`'s AAudio host.
pub struct AndroidAudioHost {
    renderer: Arc<Mutex<Renderer>>,
    active: Option<ActiveStream>,
    last_request: Option<Request>,
    paused: bool,
    lifecycle: AudioLifecycle,
}

impl AndroidAudioHost {
    pub fn new(renderer: Arc<Mutex<Renderer>>, lifecycle: AudioLifecycle) -> Self {
        Self { renderer, active: None, last_request: None, paused: false, lifecycle }
    }

    /// Applies pause/resume transitions signaled by `MainActivity` or audio focus loss.
    pub fn sync_lifecycle(&mut self) {
        let want_pause = self.lifecycle.should_pause();
        if !self.lifecycle.take_changed() && want_pause == self.paused {
            return;
        }
        if want_pause {
            self.paused = true;
            if let Some(active) = &self.active {
                active.signals.live.store(false, Ordering::Release);
                let _ = active._stream.pause();
            }
        } else {
            self.paused = false;
            let failed = self.active.as_ref().is_some_and(|a| a.signals.failed.load(Ordering::Relaxed));
            if failed {
                self.active = None;
            }
            if let Some(active) = &self.active {
                active.signals.live.store(true, Ordering::Release);
                if active._stream.play().is_err() {
                    self.active = None;
                }
            }
            if self.active.is_none()
                && let Some(req) = self.last_request.clone()
                && let Ok(active) = open_stream(&req, &self.renderer)
            {
                self.active = Some(active);
            }
        }
    }
}

impl AudioSettingsHost for AndroidAudioHost {
    fn outputs(&self) -> Vec<String> {
        let host = cpal::default_host();
        let mut list: Vec<String> = host
            .output_devices()
            .ok()
            .into_iter()
            .flatten()
            .filter_map(|d| d.description().map(|desc| desc.name().to_owned()).ok())
            .collect();
        if list.is_empty() {
            list.push("AAudio Default".into());
        }
        list
    }

    fn inputs(&self) -> Vec<String> {
        // Audio input recording is intentionally disabled in this core Android build (no RECORD_AUDIO permission).
        Vec::new()
    }

    fn apply(&mut self, prefs: &Prefs) -> Result<String, String> {
        let req = Request { buffer: prefs.buffer_size, rate: prefs.sample_rate };
        self.last_request = Some(req.clone());
        // Drop previous stream cleanly before opening the replacement.
        self.active = None;
        let active = open_stream(&req, &self.renderer)?;
        if self.paused || self.lifecycle.should_pause() {
            active.signals.live.store(false, Ordering::Release);
            let _ = active._stream.pause();
            self.paused = true;
        }
        let desc = active.description.clone();
        self.active = Some(active);
        Ok(desc)
    }

    fn latency(&self) -> Option<Latency> {
        let active = self.active.as_ref()?;
        let frames = active.signals.block.load(Ordering::Relaxed);
        Some(Latency { frames, rate: active.rate })
    }
}

fn open_stream(req: &Request, renderer: &Arc<Mutex<Renderer>>) -> Result<ActiveStream, String> {
    let host = cpal::default_host();
    let device = host.default_output_device().ok_or_else(|| "no Android audio output device".to_string())?;
    let default = device.default_output_config().map_err(|e| e.to_string())?;
    let chosen_cfg = if req.rate != 0 && req.rate != default.sample_rate() {
        device
            .supported_output_configs()
            .ok()
            .into_iter()
            .flatten()
            .filter(|c| c.channels() == default.channels())
            .filter_map(|c| c.try_with_sample_rate(req.rate))
            .max_by_key(|c| c.sample_format() == default.sample_format())
            .unwrap_or(default)
    } else {
        default
    };

    let mut config = chosen_cfg.config();
    let target_buffer = if req.buffer != 0 { req.buffer } else { DEFAULT_ANDROID_BUFFER_FRAMES };
    config.buffer_size = cpal::BufferSize::Fixed(match chosen_cfg.buffer_size() {
        cpal::SupportedBufferSize::Range { min, max } => target_buffer.max(*min).min(*max),
        cpal::SupportedBufferSize::Unknown => target_buffer,
    });

    let signals = Arc::new(Signals::default());
    let stream = match chosen_cfg.sample_format() {
        cpal::SampleFormat::F32 => build_typed::<f32>(&device, &config, renderer.clone(), signals.clone()),
        cpal::SampleFormat::I16 => build_typed::<i16>(&device, &config, renderer.clone(), signals.clone()),
        cpal::SampleFormat::U16 => build_typed::<u16>(&device, &config, renderer.clone(), signals.clone()),
        cpal::SampleFormat::I32 => build_typed::<i32>(&device, &config, renderer.clone(), signals.clone()),
        other => return Err(format!("unsupported AAudio sample format {other:?}")),
    }?;

    // Retune renderer outside the audio callback before flipping `live` true.
    {
        let basis = renderer.lock().unwrap_or_else(PoisonError::into_inner).basis();
        let staged = basis.retune(config.sample_rate as f32);
        let replaced = renderer.lock().unwrap_or_else(PoisonError::into_inner).install(staged);
        drop(replaced);
    }

    stream.play().map_err(|e| e.to_string())?;
    signals.live.store(true, Ordering::Release);

    let dev_name = device.description().map(|d| d.name().to_owned()).unwrap_or_else(|_| "AAudio Default".into());
    let description = format!("{dev_name}\n{} Hz, {} ch (AAudio)", config.sample_rate, config.channels);
    Ok(ActiveStream { _stream: stream, description, rate: config.sample_rate, signals })
}

fn build_typed<T: SizedSample + FromSample<f32>>(
    device: &cpal::Device,
    config: &cpal::StreamConfig,
    renderer: Arc<Mutex<Renderer>>,
    signals: Arc<Signals>,
) -> Result<cpal::Stream, String> {
    let channels = usize::from(config.channels).max(1);
    let mut stereo: Vec<f32> = Vec::with_capacity(2 * 8192);
    let mut callback = Callback::default();
    let failed = signals.clone();
    device
        .build_output_stream(
            *config,
            move |out: &mut [T], _info: &cpal::OutputCallbackInfo| {
                let frames = out.len() / channels;
                signals.block.store(u32::try_from(frames).unwrap_or(u32::MAX), Ordering::Relaxed);
                stereo.resize(frames * 2, 0.0);
                if signals.live.load(Ordering::Acquire) {
                    let started = std::time::Instant::now();
                    callback.fill(&renderer, &mut stereo, || started.elapsed().as_secs_f64());
                } else {
                    stereo.fill(0.0);
                }
                for (frame, s) in out.chunks_mut(channels).zip(stereo.as_chunks::<2>().0) {
                    for (c, sample) in frame.iter_mut().enumerate() {
                        let v = match (channels, c) {
                            (1, _) => (s[0] + s[1]) * 0.5,
                            (_, 0) => s[0],
                            (_, 1) => s[1],
                            _ => 0.0,
                        };
                        *sample = T::from_sample(v);
                    }
                }
            },
            move |err| {
                if ends_stream(err.kind()) {
                    log::error!("AAudio stream error: {err}");
                    failed.failed.store(true, Ordering::Relaxed);
                } else {
                    log::warn!("AAudio stream warning: {err}");
                }
            },
            None,
        )
        .map_err(|e| e.to_string())
}
