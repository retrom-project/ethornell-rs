//! Thread-free on-demand streaming Kira `Sound` for single-threaded hosts
//! (WebAssembly). Decodes Vorbis/WAV/MPEG packets incrementally as the audio
//! pump consumes frames instead of decoding an entire multi-minute BGM track
//! synchronously on the engine thread.
use crate::streamed::StreamedDecoder;
use kira::OutputDestination;
use kira::clock::clock_info::ClockInfoProvider;
use kira::dsp::Frame;
use kira::modulator::value_provider::ModulatorValueProvider;
use kira::sound::{FromFileError, PlaybackState, Sound, SoundData};
use kira::tween::Tween;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex};

#[derive(Clone, Copy, Debug)]
pub(crate) struct InlineStreamSettings {
    pub(crate) volume: f64,
    pub(crate) playback_rate: f64,
    pub(crate) panning: f64,
    pub(crate) fade_in_ms: u64,
    pub(crate) loop_start: Option<usize>,
    pub(crate) start_ms: u64,
}

#[derive(Clone, Copy, Debug)]
enum StreamCommand {
    Stop(Tween),
    Pause(Tween),
    Resume(Tween),
    SetVolume(f64, Tween),
    SetPanning(f64, Tween),
}

#[derive(Clone)]
pub(crate) struct InlineStreamHandle {
    state: Arc<AtomicU8>,
    commands: Arc<Mutex<VecDeque<StreamCommand>>>,
}

impl InlineStreamHandle {
    pub(crate) fn state(&self) -> PlaybackState {
        decode_state(self.state.load(Ordering::Acquire))
    }

    fn send(&self, command: StreamCommand) -> Result<(), kira::CommandError> {
        let mut queue = self
            .commands
            .lock()
            .map_err(|_| kira::CommandError::CommandQueueFull)?;
        queue.push_back(command);
        Ok(())
    }

    pub(crate) fn stop(&mut self, tween: Tween) -> Result<(), kira::CommandError> {
        if tween.duration.is_zero() {
            self.state
                .store(encode_state(PlaybackState::Stopped), Ordering::Release);
        }
        self.send(StreamCommand::Stop(tween))
    }

    pub(crate) fn pause(&mut self, tween: Tween) -> Result<(), kira::CommandError> {
        if tween.duration.is_zero() {
            self.state
                .store(encode_state(PlaybackState::Paused), Ordering::Release);
        }
        self.send(StreamCommand::Pause(tween))
    }

    pub(crate) fn resume(&mut self, tween: Tween) -> Result<(), kira::CommandError> {
        self.send(StreamCommand::Resume(tween))
    }

    #[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
    pub(crate) fn set_volume(&mut self, volume: f64, tween: Tween) -> Result<(), kira::CommandError> {
        self.send(StreamCommand::SetVolume(volume.clamp(0.0, 1.0), tween))
    }

    #[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
    pub(crate) fn set_panning(&mut self, panning: f64, tween: Tween) -> Result<(), kira::CommandError> {
        self.send(StreamCommand::SetPanning(panning.clamp(0.0, 1.0), tween))
    }
}

pub(crate) struct InlineStreamData {
    decoder: StreamedDecoder,
    settings: InlineStreamSettings,
}

impl InlineStreamData {
    pub(crate) fn new(decoder: StreamedDecoder, settings: InlineStreamSettings) -> Self {
        Self { decoder, settings }
    }
}

impl SoundData for InlineStreamData {
    type Error = FromFileError;
    type Handle = InlineStreamHandle;

    fn into_sound(mut self) -> Result<(Box<dyn Sound>, Self::Handle), Self::Error> {
        let sample_rate = self.decoder.output_sample_rate().max(1);
        if self.settings.start_ms > 0 {
            let target = ((self.settings.start_ms as u128 * sample_rate as u128) / 1000) as usize;
            let _ = self.decoder.seek_frame(target);
        }
        let state = Arc::new(AtomicU8::new(encode_state(PlaybackState::Playing)));
        let commands = Arc::new(Mutex::new(VecDeque::new()));
        let handle = InlineStreamHandle {
            state: Arc::clone(&state),
            commands: Arc::clone(&commands),
        };
        let fade = if self.settings.fade_in_ms > 0 {
            Ramp::ramping(0.0, 1.0, self.settings.fade_in_ms as f64 / 1000.0)
        } else {
            Ramp::constant(1.0)
        };
        let sound = InlineStreamSound {
            decoder: self.decoder,
            buffer: VecDeque::with_capacity(4096),
            prev: Frame::ZERO,
            next: Frame::ZERO,
            primed: false,
            eof: false,
            frac: 0.0,
            source_rate: f64::from(sample_rate),
            playback_rate: self.settings.playback_rate.clamp(0.01, 16.0),
            loop_start: self.settings.loop_start,
            volume: Ramp::constant(self.settings.volume.clamp(0.0, 1.0)),
            panning: Ramp::constant(self.settings.panning.clamp(0.0, 1.0)),
            fade,
            state: PlaybackState::Playing,
            shared_state: state,
            commands,
        };
        Ok((Box::new(sound), handle))
    }
}

#[derive(Clone, Copy, Debug)]
struct Ramp {
    current: f64,
    start: f64,
    target: f64,
    elapsed: f64,
    duration: f64,
}

impl Ramp {
    fn constant(value: f64) -> Self {
        Self {
            current: value,
            start: value,
            target: value,
            elapsed: 0.0,
            duration: 0.0,
        }
    }

    fn ramping(start: f64, target: f64, duration: f64) -> Self {
        if duration <= 0.0 {
            Self::constant(target)
        } else {
            Self {
                current: start,
                start,
                target,
                elapsed: 0.0,
                duration,
            }
        }
    }

    fn set(&mut self, target: f64, tween: Tween) {
        let duration = tween.duration.as_secs_f64();
        if duration <= 0.0 {
            self.current = target;
            self.start = target;
            self.target = target;
            self.elapsed = 0.0;
            self.duration = 0.0;
        } else {
            self.start = self.current;
            self.target = target;
            self.elapsed = 0.0;
            self.duration = duration;
        }
    }

    fn update(&mut self, dt: f64) -> bool {
        if self.duration <= 0.0 {
            return true;
        }
        self.elapsed += dt.max(0.0);
        if self.elapsed >= self.duration {
            self.current = self.target;
            self.duration = 0.0;
            true
        } else {
            let t = self.elapsed / self.duration;
            self.current = self.start + (self.target - self.start) * t;
            false
        }
    }
}

struct InlineStreamSound {
    decoder: StreamedDecoder,
    buffer: VecDeque<Frame>,
    prev: Frame,
    next: Frame,
    primed: bool,
    eof: bool,
    frac: f64,
    source_rate: f64,
    playback_rate: f64,
    loop_start: Option<usize>,
    volume: Ramp,
    panning: Ramp,
    fade: Ramp,
    state: PlaybackState,
    shared_state: Arc<AtomicU8>,
    commands: Arc<Mutex<VecDeque<StreamCommand>>>,
}

impl InlineStreamSound {
    fn set_state(&mut self, state: PlaybackState) {
        self.state = state;
        self.shared_state.store(encode_state(state), Ordering::Release);
    }

    fn pull_source_frame(&mut self) -> Option<Frame> {
        if let Some(frame) = self.buffer.pop_front() {
            return Some(frame);
        }
        if self.eof {
            return None;
        }
        let mut looped = false;
        loop {
            match self.decoder.decode_chunk() {
                Ok(frames) if !frames.is_empty() => {
                    self.buffer.extend(frames);
                    return self.buffer.pop_front();
                }
                Ok(_) => {
                    if !looped && let Some(loop_at) = self.loop_start {
                        looped = true;
                        if self.decoder.seek_frame(loop_at).is_ok() {
                            continue;
                        }
                    }
                    self.eof = true;
                    return None;
                }
                Err(_) => {
                    self.eof = true;
                    return None;
                }
            }
        }
    }

    fn ensure_primed(&mut self) -> bool {
        if self.primed {
            return true;
        }
        let Some(first) = self.pull_source_frame() else {
            self.set_state(PlaybackState::Stopped);
            return false;
        };
        self.prev = first;
        self.next = self.pull_source_frame().unwrap_or(first);
        self.primed = true;
        true
    }
}

impl Sound for InlineStreamSound {
    fn output_destination(&mut self) -> OutputDestination {
        OutputDestination::Track(kira::track::TrackId::Main)
    }

    fn on_start_processing(&mut self) {
        let pending = {
            let Ok(mut queue) = self.commands.lock() else {
                return;
            };
            std::mem::take(&mut *queue)
        };
        for command in pending {
            match command {
                StreamCommand::Stop(tween) => {
                    if tween.duration.is_zero() {
                        self.set_state(PlaybackState::Stopped);
                    } else {
                        self.set_state(PlaybackState::Stopping);
                        self.fade.set(0.0, tween);
                    }
                }
                StreamCommand::Pause(tween) => {
                    if self.state == PlaybackState::Stopped {
                        continue;
                    }
                    if tween.duration.is_zero() {
                        self.set_state(PlaybackState::Paused);
                        self.fade.set(0.0, tween);
                    } else {
                        self.set_state(PlaybackState::Pausing);
                        self.fade.set(0.0, tween);
                    }
                }
                StreamCommand::Resume(tween) => {
                    if self.state == PlaybackState::Stopped {
                        continue;
                    }
                    self.set_state(PlaybackState::Playing);
                    self.fade.set(1.0, tween);
                }
                StreamCommand::SetVolume(volume, tween) => self.volume.set(volume, tween),
                StreamCommand::SetPanning(panning, tween) => self.panning.set(panning, tween),
            }
        }
    }

    fn process(
        &mut self,
        dt: f64,
        _clock_info_provider: &ClockInfoProvider,
        _modulator_value_provider: &ModulatorValueProvider,
    ) -> Frame {
        self.volume.update(dt);
        self.panning.update(dt);
        let fade_done = self.fade.update(dt);
        if fade_done {
            match self.state {
                PlaybackState::Pausing => self.set_state(PlaybackState::Paused),
                PlaybackState::Stopping => self.set_state(PlaybackState::Stopped),
                _ => {}
            }
        }
        if matches!(self.state, PlaybackState::Paused | PlaybackState::Stopped) {
            return Frame::ZERO;
        }
        if !self.ensure_primed() {
            return Frame::ZERO;
        }
        let t = self.frac as f32;
        let sample = Frame::new(
            self.prev.left + (self.next.left - self.prev.left) * t,
            self.prev.right + (self.next.right - self.prev.right) * t,
        );
        self.frac += dt.max(0.0) * self.source_rate * self.playback_rate;
        let steps = self.frac.floor() as usize;
        if steps > 0 {
            self.frac -= steps as f64;
            for _ in 0..steps {
                self.prev = self.next;
                match self.pull_source_frame() {
                    Some(frame) => self.next = frame,
                    None => {
                        self.set_state(PlaybackState::Stopped);
                        break;
                    }
                }
            }
        }
        let gain = (self.volume.current * self.fade.current) as f32;
        Frame::new(sample.left * gain, sample.right * gain).panned(self.panning.current as f32)
    }

    fn finished(&self) -> bool {
        self.state == PlaybackState::Stopped
    }
}

fn encode_state(state: PlaybackState) -> u8 {
    match state {
        PlaybackState::Playing => 0,
        PlaybackState::Pausing => 1,
        PlaybackState::Paused => 2,
        PlaybackState::Stopping => 3,
        PlaybackState::Stopped => 4,
    }
}

fn decode_state(raw: u8) -> PlaybackState {
    match raw {
        0 => PlaybackState::Playing,
        1 => PlaybackState::Pausing,
        2 => PlaybackState::Paused,
        3 => PlaybackState::Stopping,
        _ => PlaybackState::Stopped,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kira::manager::backend::mock::{MockBackend, MockBackendSettings};
    use kira::manager::{AudioManager, AudioManagerSettings};
    use std::time::Duration;

    fn pcm_wave(sample_rate: u32, frames: usize, value: i16) -> Vec<u8> {
        let payload_len = frames * 4;
        let mut bytes = Vec::with_capacity(44 + payload_len);
        bytes.extend_from_slice(b"RIFF");
        bytes.extend_from_slice(&(36 + payload_len as u32).to_le_bytes());
        bytes.extend_from_slice(b"WAVEfmt ");
        bytes.extend_from_slice(&16u32.to_le_bytes());
        bytes.extend_from_slice(&1u16.to_le_bytes());
        bytes.extend_from_slice(&2u16.to_le_bytes());
        bytes.extend_from_slice(&sample_rate.to_le_bytes());
        bytes.extend_from_slice(&(sample_rate * 4).to_le_bytes());
        bytes.extend_from_slice(&4u16.to_le_bytes());
        bytes.extend_from_slice(&16u16.to_le_bytes());
        bytes.extend_from_slice(b"data");
        bytes.extend_from_slice(&(payload_len as u32).to_le_bytes());
        for _ in 0..frames {
            bytes.extend_from_slice(&value.to_le_bytes());
            bytes.extend_from_slice(&value.to_le_bytes());
        }
        bytes
    }

    #[test]
    fn inline_stream_plays_loops_pauses_and_stops_incrementally() {
        let mut manager = AudioManager::<MockBackend>::new(AudioManagerSettings {
            backend_settings: MockBackendSettings { sample_rate: 48_000 },
            ..Default::default()
        })
        .unwrap();
        let intro = pcm_wave(48_000, 128, 16_000);
        let body = pcm_wave(48_000, 128, 8_000);
        let decoder = StreamedDecoder::new(Some((intro, None)), (body, None), 1.0).unwrap();
        let loop_start = decoder.body_start();
        let mut handle = manager
            .play(InlineStreamData::new(
                decoder,
                InlineStreamSettings {
                    volume: 1.0,
                    playback_rate: 1.0,
                    panning: 0.5,
                    fade_in_ms: 0,
                    loop_start: Some(loop_start),
                    start_ms: 0,
                },
            ))
            .unwrap();
        let backend = manager.backend_mut();
        backend.on_start_processing();
        let mut intro_seen = false;
        let mut loop_seen = false;
        for _ in 0..512 {
            let f = backend.process();
            if f.left > 0.35 {
                intro_seen = true;
            }
            if f.left > 0.1 && f.left < 0.3 {
                loop_seen = true;
            }
        }
        assert!(intro_seen && loop_seen, "expected intro then looped body frames");
        assert_eq!(handle.state(), PlaybackState::Playing);

        handle
            .pause(Tween {
                duration: Duration::ZERO,
                ..Default::default()
            })
            .unwrap();
        backend.on_start_processing();
        assert_eq!(backend.process(), Frame::ZERO);
        assert_eq!(handle.state(), PlaybackState::Paused);

        handle
            .resume(Tween {
                duration: Duration::ZERO,
                ..Default::default()
            })
            .unwrap();
        backend.on_start_processing();
        assert!(backend.process().left > 0.05);

        handle
            .stop(Tween {
                duration: Duration::ZERO,
                ..Default::default()
            })
            .unwrap();
        backend.on_start_processing();
        assert_eq!(backend.process(), Frame::ZERO);
        assert_eq!(handle.state(), PlaybackState::Stopped);
    }
}
