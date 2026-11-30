//! The SoundCraft mix engine.
//!
//! [`MixEngine::render`] produces one block of the main output for a session at a timeline
//! position: clips (with clip gain and fades) → trim/phase → inserts → pre-fader sends → fader and
//! mute (with automation) → pan → post-fader sends → busses → aux inputs → main → master faders.
//! The same code drives realtime playback and offline bounces, so what you hear is what you get.
//! Steady-state rendering does not allocate.
//!
//! ## Surround
//! The main mix has the format of the session's main output path ([`Session::main_format`]:
//! stereo by default, up to 16 channels such as 7.1.4 or 9.1.6) and every bus has its own format.
//! Channels are in SMPTE / WAV order (L R C LFE Ls Rs …, see
//! [`ChannelFormat::speakers`](soundcraft_model::ChannelFormat::speakers)). Routing a strip into a
//! destination builds a gain matrix per block:
//! - mono/stereo sources into a stereo destination use the stereo pan exactly as before;
//! - into a multichannel destination they use the track's [`SurroundPan`] (pairwise
//!   constant-power panner over the speaker layout, see `soundcraft_dsp::pan::surround_gains`),
//!   or go to L/R with the stereo pan when the track has no surround pan;
//! - sources whose format equals the destination's pass straight through, channel for channel;
//! - other multichannel sources fold to stereo with ITU-R BS.775 coefficients (C and surrounds at
//!   -3 dB, LFE dropped), or map speaker by speaker into other multichannel layouts.
//!
//! ## Plugin instances and threads
//! [`MixEngine::sync`] brings plugin instances in line with the session. Built-in plugins are
//! cheap (allocation only) and are always created there, on whichever thread renders. Hosted
//! third-party plugins (`clap:` / `vst3:` ids, see [`is_third_party`]) are expensive and have
//! main-thread rules, so a realtime host keeps them off the audio thread:
//! - with [`MixEngine::set_external_instances`]`(true)` (realtime playback), `sync` never creates a
//!   third-party plugin. The host's control (UI) thread creates them with [`create_instance`] from
//!   [`instance_specs`] (restoring each insert's stored [`Insert::state`] and calling `prepare`
//!   there), and hands them over with [`MixEngine::adopt`]; `sync` then moves the matching one
//!   into its slot. A slot whose instance has not arrived yet passes audio through.
//! - every instance `sync` replaces or removes (built-in or not) goes to a retired list instead of
//!   being dropped; the host takes it with [`MixEngine::take_retired`] and drops it on the control
//!   thread, so plugin destruction never runs on the audio thread either.
//! - without external instances (the default: offline [`render_range`], bounces, tests) `sync`
//!   creates third-party plugins itself, synchronously, restores their stored state before the
//!   first `process`, and drops retired instances at the end of `sync`.
//!
//! An instance starts from its stored state; the insert's parameter values are then applied on
//! top before the first block (the session's values are kept in step with the plugin, including
//! edits made in its own editor, so both agree; the state carries everything else). A host reads
//! states back for saving through each instance's [`Plugin::state_reader`], on its UI thread.
//!
//! A built-in instrument's parameter values are applied the same way. A sample-playing
//! instrument (the Sampler) is handed the decoded audio of its insert's
//! [`Insert::sample`] source straight from the session's pool, shared and never copied.
//!
//! [`Insert::state`]: soundcraft_model::Insert::state
//! [`Insert::sample`]: soundcraft_model::Insert::sample
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unimplemented, clippy::todo, clippy::unreachable)]

mod pad_fx;

use soundcraft_dsp::pan::{PanLaw, SpeakerPos, SurroundParams, gains};
use soundcraft_dsp::{Plugin, SampleSource, Transport, db_to_gain};
use soundcraft_midi::CtrlKind;
use soundcraft_model::{
    AutoParam, BusId, ChannelFormat, Clip, ClipContent, Route, Session, SourceAudio, Speaker, SurroundPan, Track, TrackId, TrackKind,
};
use soundcraft_time::{Range, Samples, TICKS_PER_QUARTER};
use std::collections::HashMap;
use std::ops::Bound;
use std::sync::Arc;

/// Default (stereo) main mix width. The actual width is [`main_channels`].
pub const MAIN_CHANNELS: usize = 2;

/// Widest strip, bus or main mix (9.1.6 / 3rd-order Ambisonics). Wider formats are truncated.
pub const MAX_CHANNELS: usize = 16;

/// Number of channels of a session's main mix.
pub fn main_channels(s: &Session) -> usize {
    s.main_format().channels().clamp(MAIN_CHANNELS, MAX_CHANNELS)
}

pub fn device_channels(session: &Session) -> usize {
    session.outputs.iter().map(|path| usize::from(path.first_channel).saturating_add(path.format.channels())).max().unwrap_or_else(|| main_channels(session)).clamp(2, 64)
}

/// Slot index used for a track's instrument plugin in [`InstanceSpec`] and [`PreparedInstance`]
/// (insert slots use their index).
pub const INSTRUMENT_SLOT: usize = usize::MAX;

pub fn drum_pad_slot(note: u8, slot: usize) -> Option<usize> {
    let index = note.checked_sub(36).filter(|index| *index < 16)?;
    (slot < soundcraft_model::INSERT_SLOTS).then(|| 256 + usize::from(index) * soundcraft_model::INSERT_SLOTS + slot)
}

pub fn decode_drum_pad_slot(address: usize) -> Option<(u8, usize)> {
    let index = address.checked_sub(256)?;
    (index < 16 * soundcraft_model::INSERT_SLOTS).then_some(((36 + index / soundcraft_model::INSERT_SLOTS) as u8, index % soundcraft_model::INSERT_SLOTS))
}

/// Hosted third-party plugin ids (CLAP or VST3): created off the audio thread in realtime use.
pub fn is_third_party(id: &str) -> bool {
    id.starts_with(soundcraft_clap_host::ID_PREFIX)
        || id.starts_with(soundcraft_vst3_host::ID_PREFIX)
        || id.starts_with(soundcraft_au_host::ID_PREFIX)
}

/// A third-party plugin instance a session needs: which slot, which plugin, how many channels,
/// and the state to restore.
#[derive(Debug, Clone, PartialEq)]
pub struct InstanceSpec {
    pub track: TrackId,
    /// Insert slot index, or [`INSTRUMENT_SLOT`].
    pub slot: usize,
    pub id: String,
    /// Channel count the instance is prepared for.
    pub ch: usize,
    /// Decoded [`Insert::state`](soundcraft_model::Insert::state).
    pub state: Option<Vec<u8>>,
}

/// A plugin instance created and prepared off the audio thread, handed to [`MixEngine::adopt`].
pub struct PreparedInstance {
    pub track: TrackId,
    pub slot: usize,
    pub id: String,
    pub ch: usize,
    pub plugin: Box<dyn Plugin>,
}

/// Every third-party plugin slot (inserts and instruments) of a session, with the channel count
/// [`MixEngine::sync`] prepares it for. Inactive and master tracks are included (they have strips).
pub fn instance_specs(s: &Session) -> Vec<InstanceSpec> {
    let main_ch = main_channels(s);
    let mut out = Vec::new();
    for t in &s.tracks {
        let ch = strip_channels(t, s, main_ch);
        for (i, ins) in t.mixer.inserts.iter().enumerate() {
            if let Some(ins) = ins
                && is_third_party(&ins.plugin)
            {
                out.push(InstanceSpec { track: t.id, slot: i, id: ins.plugin.clone(), ch, state: ins.state_bytes() });
            }
        }
        if let Some(instrument) = &t.instrument
            && instrument.plugin == "drum_rack"
        {
            for (note, slots) in &instrument.pad_effects {
                for (index, insert) in slots.iter().enumerate() {
                    if let Some(insert) = insert
                        && is_third_party(&insert.plugin)
                        && let Some(slot) = drum_pad_slot(*note, index)
                    {
                        out.push(InstanceSpec { track: t.id, slot, id: insert.plugin.clone(), ch: ch.max(2), state: insert.state_bytes() });
                    }
                }
            }
        }
        if let Some(ins) = &t.instrument
            && is_third_party(&ins.plugin)
        {
            out.push(InstanceSpec { track: t.id, slot: INSTRUMENT_SLOT, id: ins.plugin.clone(), ch: ch.max(2), state: ins.state_bytes() });
        }
    }
    out
}

/// A plugin made by [`create_instance`].
pub struct NewInstance {
    pub plugin: Box<dyn Plugin>,
    /// The plugin refused the stored state and starts from its defaults.
    pub refused_state: bool,
}

/// Creates a plugin (built-in or hosted), restores `state` (if any) and prepares it. Expensive
/// for third-party plugins: in realtime use, call it on the control thread.
pub fn create_instance(id: &str, state: Option<&[u8]>, sample_rate: f32, max_block: usize, ch: usize) -> Option<NewInstance> {
    let mut plugin = create_plugin(id)?;
    let refused_state = state.is_some_and(|st| !plugin.load_state(st));
    if refused_state {
        log::warn!("{id}: the plugin did not accept its stored state");
    }
    plugin.prepare(sample_rate, max_block, ch);
    Some(NewInstance { plugin, refused_state })
}

/// Peak meter values for one strip (linear, per channel, max over the last block).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct StripMeter {
    /// First two channels (mono strips repeat channel 0), for stereo meters.
    pub peak: [f32; 2],
    /// Every channel of the strip (or of the main mix).
    pub peaks: Vec<f32>,
    /// Gain reduction of the first dynamics insert, dB.
    pub gain_reduction_db: f32,
    pub plugin_failures: PluginFailures,
}

/// How often a strip's plugins were taken out of the signal path for putting out NaN or infinity.
/// Each stays out until the engine is next reset (playback starts or stops).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct PluginFailures {
    /// It only grows.
    pub count: u32,
    /// The slot of the latest: an insert index or [`INSTRUMENT_SLOT`].
    pub last: usize,
}

impl PluginFailures {
    fn record(&mut self, slot: usize) {
        self.count = self.count.wrapping_add(1);
        self.last = slot;
    }
}

impl StripMeter {
    /// Copy another meter without reallocating once the channel count is stable.
    pub fn copy_from(&mut self, o: &StripMeter) {
        self.peak = o.peak;
        self.peaks.clone_from(&o.peaks);
        self.gain_reduction_db = o.gain_reduction_db;
        self.plugin_failures = o.plugin_failures;
    }

    fn measure(&mut self, bufs: &[Vec<f32>], frames: usize, gr: f32) {
        if self.peaks.len() != bufs.len() {
            self.peaks.resize(bufs.len(), 0.0);
        }
        for (p, b) in self.peaks.iter_mut().zip(bufs.iter()) {
            *p = peak(b.get(..frames).unwrap_or(&[]));
        }
        let last = self.peaks.len().saturating_sub(1);
        self.peak = [self.peaks.first().copied().unwrap_or(0.0), self.peaks.get(1.min(last)).copied().unwrap_or(0.0)];
        self.gain_reduction_db = gr;
    }
}

/// A bus: its format and one buffer per channel.
struct BusBuf {
    fmt: ChannelFormat,
    buf: Vec<Vec<f32>>,
    arrival: usize,
    master_latency: usize,
    master_processed: bool,
}

struct PluginSlot {
    id: String,
    /// Channel count the plugin was prepared for.
    ch: usize,
    plugin: Box<dyn Plugin>,
    /// Last values pushed to the plugin, in the insert's parameter-map order.
    applied: Vec<f32>,
    failed: bool,
    sample: Vec<Vec<f32>>,
    pending: bool,
    outputs: Vec<Vec<Vec<f32>>>,
    key_audio: Vec<Vec<f32>>,
    key_delay: DelayLine,
}

struct Strip {
    buf: Vec<Vec<f32>>,
    /// Pre-fader copy for pre-fader sends.
    pre: Vec<Vec<f32>>,
    scratch: Vec<f32>,
    plugins: Vec<Option<PluginSlot>>,
    instrument: Option<PluginSlot>,
    /// The pool audio handed to the instrument with `set_sample` (sample-playing instruments).
    sample: Option<Arc<SourceAudio>>,
    pad_samples: [Option<Arc<SourceAudio>>; 16],
    pad_effects: pad_fx::PadEffects,
    /// MIDI notes currently sounding on the instrument (pitch), for note-offs at stops/seek.
    held: Vec<u8>,
    /// The instrument's next block starts somewhere new: send it the controllers in effect there.
    chase: bool,
    muted: bool,
    gr: f32,
    /// Per-clip effect chains (Clip Effects) and a scratch buffer to render clips into.
    clip_fx: HashMap<u64, ClipFx>,
    clipbuf: Vec<Vec<f32>>,
    instrumentbuf: Vec<Vec<f32>>,
    /// Total latency of the active inserts (samples).
    latency: usize,
    arrival: usize,
    send_align: Vec<DelayLine>,
    sendbuf: Vec<Vec<f32>>,
    out_extra: DelayLine,
    input_align: DelayLine,
    outbuf: Vec<Vec<f32>>,
    failures: PluginFailures,
    solo_audible: bool,
}

fn inherit_slot(next: &mut Option<PluginSlot>, old: &mut Option<PluginSlot>) {
    if let (Some(next), Some(old)) = (next, old)
        && next.id == old.id && next.ch == old.ch && !old.pending
    {
        std::mem::swap(&mut next.plugin, &mut old.plugin);
        std::mem::swap(&mut next.outputs, &mut old.outputs);
        if next.key_delay.bufs.is_empty() { std::mem::swap(&mut next.key_delay, &mut old.key_delay); }
        else { inherit_delay(&mut next.key_delay, &mut old.key_delay); }
        std::mem::swap(&mut next.pending, &mut old.pending);
        std::mem::swap(&mut next.failed, &mut old.failed);
        next.applied.fill(f32::NAN);
    }
}

fn inherit_delay(next: &mut DelayLine, old: &mut DelayLine) {
    if next.bufs.len() == old.bufs.len() && next.bufs.first().map(Vec::len) <= old.bufs.first().map(Vec::len) {
        std::mem::swap(next, old);
    }
}

/// Most latency delay compensation handles: 2^20 samples, about 22 s at 48 kHz. A strip reports
/// at most this, whatever its plugins claim, so a bogus value can't stall offline renders.
const MAX_LATENCY: usize = 1 << 20;

/// A multichannel delay line (samples), resized only when the delay changes.
#[derive(Default)]
struct DelayLine {
    bufs: Vec<Vec<f32>>,
    idx: usize,
    len: usize,
    tap: f64,
    remaining: usize,
    history: usize,
    overflow: bool,
    queued: Option<usize>,
}

impl DelayLine {
    fn set(&mut self, len: usize, ch: usize) {
        let capacity = self.bufs.first().map_or(0, Vec::len).saturating_sub(1);
        self.overflow = len > capacity || self.bufs.len() != ch;
        let len = len.min(capacity);
        if self.len == len { self.queued = None; return; }
        if self.remaining > 0 { self.queued = Some(len); return; }
        if self.history == 0 {
            self.tap = len as f64;
            self.remaining = 0;
        } else {
            self.tap = self.len as f64;
            self.remaining = 128;
        }
        self.len = len;
    }

    fn reserve(&mut self, delay: usize, channels: usize) {
        let size = delay.min(1 << 24).saturating_add(1).max(2);
        if self.bufs.len() == channels && self.bufs.first().is_some_and(|buffer| buffer.len() >= size) { return; }
        let mut next = vec![vec![0.0; size]; channels];
        let old_size = self.bufs.first().map_or(0, Vec::len);
        let kept = self.history.min(old_size).min(size.saturating_sub(1));
        for (old, new) in self.bufs.iter().zip(&mut next) {
            for age in 1..=kept {
                if let (Some(value), Some(destination)) = (old.get((self.idx + old_size - age) % old_size.max(1)), new.get_mut(size - age)) {
                    *destination = *value;
                }
            }
        }
        self.bufs = next;
        self.idx = 0;
        self.history = kept;
    }
    fn process(&mut self, io: &mut [Vec<f32>], frames: usize) {
        let size = self.bufs.first().map_or(0, Vec::len);
        if size == 0 { return; }
        for frame in 0..frames {
            let previous = (self.tap as usize).min(size - 1);
            let blend = if self.remaining == 0 { 1.0 } else { (128 - self.remaining) as f32 / 127.0 };
            for (channel, ring) in io.iter_mut().zip(&mut self.bufs) {
                let Some(sample) = channel.get_mut(frame) else { continue };
                if let Some(destination) = ring.get_mut(self.idx) { *destination = *sample; }
                let a = ring.get((self.idx + size - previous) % size).copied().unwrap_or(0.0);
                let b = ring.get((self.idx + size - self.len.min(size - 1)) % size).copied().unwrap_or(a);
                *sample = a + (b - a) * blend;
                if self.overflow { *sample = 0.0; }
            }
            self.idx = (self.idx + 1) % size;
            self.history = self.history.saturating_add(1).min(size - 1);
            self.remaining = self.remaining.saturating_sub(1);
            if self.remaining == 0 {
                self.tap = self.len as f64;
                if let Some(delay) = self.queued.take() { self.set(delay, io.len()); }
            }
        }
    }
    fn clear(&mut self) {
        self.bufs.iter_mut().for_each(|b| b.fill(0.0));
        self.idx = 0;
        self.history = 0;
        self.tap = self.len as f64;
        self.remaining = 0;
        self.queued = None;
    }
}

/// Clip Effects: an EQ and a compressor per clip, configured from `edit.values`
/// (`clip_fx.<clip>.eq.<param>`, `clip_fx.<clip>.comp.<param>`, `clip_fx.<clip>.gain`).
struct ClipFx {
    eq: Option<Box<dyn Plugin>>,
    comp: Option<Box<dyn Plugin>>,
    gain_db: f32,
    sr: f32,
    ch: usize,
}

impl Strip {
    fn new() -> Self {
        Strip {
            buf: Vec::new(),
            pre: Vec::new(),
            scratch: Vec::new(),
            plugins: Vec::new(),
            instrument: None,
            sample: None,
            pad_samples: std::array::from_fn(|_| None),
            pad_effects: pad_fx::PadEffects::default(),
            held: Vec::new(),
            chase: true,
            muted: false,
            gr: 0.0,
            clip_fx: HashMap::new(),
            clipbuf: Vec::new(),
            instrumentbuf: Vec::new(),
            latency: 0,
            arrival: 0,
            send_align: Vec::new(),
            sendbuf: Vec::new(),
            out_extra: DelayLine::default(),
            input_align: DelayLine::default(),
            outbuf: Vec::new(),
            failures: PluginFailures::default(),
            solo_audible: false,
        }
    }
}

/// Renders sessions. Keep one per playback stream; plugin state persists across blocks.
pub struct MixEngine {
    pub preparation_required: bool,
    sample_rate: f32,
    max_block: usize,
    strips: HashMap<TrackId, Strip>,
    busses: HashMap<BusId, BusBuf>,
    main: Vec<Vec<f32>>,
    hardware: HashMap<String, BusBuf>,
    main_path: String,
    main_fmt: ChannelFormat,
    pub meters: HashMap<TrackId, StripMeter>,
    pub main_meter: StripMeter,
    pub pan_law: PanLaw,
    /// Last rendered position end (to detect seeks).
    last_end: Samples,
    /// Snapshot key of the session the strips/order were synced to.
    synced: (usize, usize, usize),
    order: Vec<usize>,
    /// Current total compensation delay (samples) of the main mix: the slowest track and aux
    /// returns, and the master faders' inserts.
    pub latency: usize,
    track_latency: usize,
    path_latency: Vec<usize>,
    main_arrival: usize,
    /// Live input for the next block (planar), set by the audio host for input monitoring.
    pub input: Vec<Vec<f32>>,
    /// Transport stopped: only monitored inputs sound (no clips).
    pub monitor_only: bool,
    pub audition_track: Option<TrackId>,
    /// Recording: record-armed tracks hear their input (auto input).
    pub recording: bool,
    /// Mix the metronome (Options > Click) into the output. Playback turns this on; offline renders
    /// (bounces, stems, exports) leave it off so the click is never printed into a file.
    pub metronome: bool,
    /// Third-party instances come from [`MixEngine::adopt`] instead of being created in `sync`.
    external: bool,
    /// Instances handed over by the host, waiting for `sync` to place them.
    adopt: HashMap<(TrackId, usize), PreparedInstance>,
    /// Instances `sync` took out of service, for the host to drop (see [`MixEngine::take_retired`]).
    retired: Vec<Box<dyn Plugin>>,
    /// Ownership workspace reused for parallel strip processing.
    work: Vec<(usize, Strip)>,
}

/// What `sync` needs to fill a slot.
struct SlotCtx<'a> {
    sr: f32,
    mb: usize,
    external: bool,
    adopt: &'a mut HashMap<(TrackId, usize), PreparedInstance>,
    retired: &'a mut Vec<Box<dyn Plugin>>,
}

impl SlotCtx<'_> {
    fn retire(&mut self, slot: Option<PluginSlot>) {
        if let Some(s) = slot {
            if !s.pending { self.retired.push(s.plugin); }
        }
    }

    /// True when the host handed over an instance for this slot. It replaces whatever the slot
    /// holds, even an instance of the same plugin: the host made it because it no longer tracks
    /// the old one (it was removed and re-added between two renders), and drives its editor.
    fn waiting(&self, t: TrackId, idx: usize) -> bool {
        self.external && self.adopt.contains_key(&(t, idx))
    }

    /// A new instance for `ins` on track `t`, slot `idx`, prepared for `ch` channels.
    fn make(&mut self, t: TrackId, idx: usize, ins: &soundcraft_model::Insert, ch: usize) -> Option<PluginSlot> {
        let third = is_third_party(&ins.plugin);
        let mut pending = false;
        let plugin = if third && self.external {
            match self.adopt.remove(&(t, idx)) {
                Some(p) if p.id == ins.plugin && p.ch == ch => Some(p.plugin),
                Some(p) => {
                    self.retired.push(p.plugin);
                    None
                }
                None => {
                    pending = true;
                    soundcraft_dsp::create("gain")
                }
            }
        } else {
            let state = if third { ins.state_bytes() } else { None };
            create_instance(&ins.plugin, state.as_deref(), self.sr, self.mb, ch).map(|n| n.plugin)
        }?;
        let count = if ins.plugin == "drum_rack" { plugin.info().params.len() } else { ins.params.len() };
        let outputs = (1..plugin.output_bus_count().min(16)).map(|index| {
            let channels = plugin.output_bus(index).map_or(0, |bus| bus.len()).min(MAX_CHANNELS);
            vec![vec![0.0; self.mb]; channels]
        }).collect();
        Some(PluginSlot { id: ins.plugin.clone(), ch, plugin, applied: vec![f32::NAN; count], failed: pending, sample: vec![vec![0.0; 1]; ch], pending, outputs, key_audio: vec![vec![0.0; self.mb]; 2], key_delay: DelayLine::default() })
    }
}

impl MixEngine {
    pub fn inherit(&mut self, previous: &mut Self, session: &Session, old_session: &Session, fresh: &[(TrackId, usize)]) {
        std::mem::swap(&mut self.input, &mut previous.input);
        if self.sample_rate != previous.sample_rate { return; }
        self.last_end = previous.last_end;
        self.audition_track = previous.audition_track;
        for track in &session.tracks {
            let (Some(next), Some(old)) = (self.strips.get_mut(&track.id), previous.strips.get_mut(&track.id)) else { continue };
            let Some(old_track) = old_session.track(track.id).filter(|old| old.kind == track.kind && old.format == track.format) else { continue };
            for (index, (next, old)) in next.plugins.iter_mut().zip(&mut old.plugins).enumerate() {
                if !fresh.contains(&(track.id, index)) { inherit_slot(next, old); }
            }
            let same_sample = match (&next.sample, &old.sample) {
                (Some(next), Some(old)) => Arc::ptr_eq(next, old),
                (None, None) => true,
                _ => false,
            } && next.pad_samples.iter().zip(&old.pad_samples).all(|(next, old)| match (next, old) {
                (Some(next), Some(old)) => Arc::ptr_eq(next, old),
                (None, None) => true,
                _ => false,
            });
            if same_sample && !fresh.contains(&(track.id, INSTRUMENT_SLOT)) {
                inherit_slot(&mut next.instrument, &mut old.instrument);
                std::mem::swap(&mut next.held, &mut old.held);
                next.chase = old.chase;
            }
            next.pad_effects.inherit(&mut old.pad_effects, track.id, fresh);
            if track.mixer.input == old_track.mixer.input { inherit_delay(&mut next.input_align, &mut old.input_align); }
            if track.mixer.output == old_track.mixer.output { inherit_delay(&mut next.out_extra, &mut old.out_extra); }
            for (index, (next, old)) in next.send_align.iter_mut().zip(&mut old.send_align).enumerate() {
                if track.mixer.sends.get(index).and_then(Option::as_ref).map(|send| &send.target)
                    == old_track.mixer.sends.get(index).and_then(Option::as_ref).map(|send| &send.target)
                { inherit_delay(next, old); }
            }
        }
    }
    pub fn new(sample_rate: f32, max_block: usize) -> Self {
        let max_block = max_block.clamp(16, 16_384);
        MixEngine {
            preparation_required: false,
            sample_rate: if sample_rate.is_finite() && sample_rate > 0.0 { sample_rate } else { 48_000.0 },
            max_block,
            strips: HashMap::new(),
            busses: HashMap::new(),
            main: vec![vec![0.0; max_block]; MAIN_CHANNELS],
            hardware: HashMap::new(),
            main_path: String::new(),
            main_fmt: ChannelFormat::Stereo,
            meters: HashMap::new(),
            main_meter: StripMeter::default(),
            pan_law: PanLaw::Minus3,
            last_end: 0,
            synced: (0, 0, 0),
            order: Vec::new(),
            latency: 0,
            track_latency: 0,
            path_latency: Vec::new(),
            main_arrival: 0,
            input: Vec::new(),
            monitor_only: false,
            audition_track: None,
            recording: false,
            metronome: false,
            external: false,
            adopt: HashMap::new(),
            retired: Vec::new(),
            work: Vec::new(),
        }
    }

    /// Realtime mode: third-party plugins are created by the host and handed over with
    /// [`MixEngine::adopt`] instead of being created in `sync` (see the crate docs).
    pub fn set_external_instances(&mut self, on: bool) {
        self.external = on;
    }

    /// Takes instances created off the audio thread; the next render's `sync` places them.
    /// An earlier instance waiting for the same slot is retired.
    pub fn adopt(&mut self, instances: Vec<PreparedInstance>) {
        for p in instances {
            if let Some(old) = self.adopt.insert((p.track, p.slot), p) {
                self.retired.push(old.plugin);
            }
        }
        // Force a re-sync so waiting slots pick their instance up.
        self.synced = (usize::MAX, usize::MAX, usize::MAX);
    }

    /// Instances taken out of service since the last call (drop them off the audio thread).
    /// Does not allocate.
    pub fn take_retired(&mut self) -> Vec<Box<dyn Plugin>> {
        std::mem::take(&mut self.retired)
    }

    /// Every instance this engine holds (strips, instruments, clip effects excluded) plus the
    /// retired and waiting ones, leaving the engine empty: hand them to another thread to drop
    /// before replacing the engine.
    pub fn drain_plugins(&mut self) -> Vec<Box<dyn Plugin>> {
        let mut out = std::mem::take(&mut self.retired);
        for st in self.strips.values_mut() {
            out.extend(st.plugins.iter_mut().filter_map(Option::take).map(|s| s.plugin));
            out.extend(st.instrument.take().map(|s| s.plugin));
            st.pad_effects.drain(&mut out);
        }
        out.extend(self.adopt.drain().map(|(_, p)| p.plugin));
        self.synced = (usize::MAX, usize::MAX, usize::MAX);
        out
    }

    pub fn max_block(&self) -> usize {
        self.max_block
    }

    pub fn delay_capacity_exceeded(&self) -> bool {
        self.strips.values().any(|strip| strip.out_extra.overflow || strip.input_align.overflow || strip.plugins.iter().flatten().chain(strip.instrument.iter()).any(|slot| slot.key_delay.overflow) || strip.send_align.iter().any(|delay| delay.overflow) || strip.pad_effects.capacity_exceeded())
    }

    /// Format of the main mix as of the last sync.
    pub fn main_format(&self) -> ChannelFormat {
        self.main_fmt
    }

    /// Channels of the main mix as of the last sync.
    pub fn main_channels(&self) -> usize {
        self.main.len()
    }

    /// Reset all plugin state (on stop / seek).
    pub fn reset(&mut self) {
        self.audition_track = None;
        for s in self.strips.values_mut() {
            for p in s.plugins.iter_mut().flatten() {
                p.plugin.reset();
                p.failed = p.pending;
            }
            if let Some(i) = &mut s.instrument {
                i.plugin.all_notes_off();
                i.plugin.reset();
                i.failed = i.pending;
            }
            s.pad_effects.reset();
            s.held.clear();
            s.chase = true;
            s.send_align.iter_mut().for_each(DelayLine::clear);
            s.out_extra.clear();
            s.input_align.clear();
            for slot in s.plugins.iter_mut().flatten().chain(s.instrument.iter_mut()) { slot.key_delay.clear(); }
        }
        for meter in self.meters.values_mut().chain(std::iter::once(&mut self.main_meter)) {
            meter.peak = [0.0; 2];
            meter.peaks.fill(0.0);
            meter.gain_reduction_db = 0.0;
        }
    }

    /// Bring plugin instances in line with the session (creates/destroys as needed). Allocates;
    /// call outside the realtime thread when the document changes, or let `render` do it.
    pub fn sync(&mut self, s: &Session) {
        if on_audio_thread() { self.preparation_required = true; return; }
        self.preparation_required = false;
        let audible = solo_audibility(s);
        let mb = self.max_block;
        let main_ch = main_channels(s);
        self.main_fmt = s.main_format();
        self.main_path = s.outputs.first().map(|path| path.name.clone()).unwrap_or_default();
        self.hardware.retain(|name, _| s.outputs.iter().any(|path| &path.name == name));
        for path in s.outputs.iter().skip(1) {
            let bus = self.hardware.entry(path.name.clone()).or_insert_with(|| BusBuf { fmt: path.format, buf: Vec::new(), arrival: 0, master_latency: 0, master_processed: false });
            bus.fmt = path.format;
            bus.buf.resize_with(path.format.channels().clamp(1, MAX_CHANNELS), || vec![0.0; mb]);
            for channel in &mut bus.buf { channel.resize(mb, 0.0); }
        }
        if self.main.len() != main_ch {
            self.main = vec![vec![0.0; mb]; main_ch];
        }
        let mut cx = SlotCtx { sr: self.sample_rate, mb, external: self.external, adopt: &mut self.adopt, retired: &mut self.retired };
        self.work.reserve(s.tracks.len().saturating_sub(self.work.len()));
        self.meters.retain(|id, _| s.track(*id).is_some_and(|track| !track.inactive));
        self.main_meter.peaks.resize(main_ch, 0.0);
        let gone: Vec<TrackId> = self.strips.keys().filter(|id| s.track(**id).is_none()).copied().collect();
        for id in gone {
            if let Some(mut st) = self.strips.remove(&id) {
                for p in st.plugins.drain(..) {
                    cx.retire(p);
                }
                cx.retire(st.instrument.take());
                st.pad_effects.retire(&mut cx);
            }
        }
        for t in &s.tracks {
            let ch = strip_channels(t, s, main_ch);
            let strip = self.strips.entry(t.id).or_insert_with(Strip::new);
            strip.solo_audible = audible.contains(&t.id);
            self.meters.entry(t.id).or_default().peaks.resize(ch, 0.0);
            strip.held.reserve(128usize.saturating_sub(strip.held.len()));
            if strip.buf.len() != ch || strip.buf.first().map_or(0, Vec::len) != mb {
                strip.buf = vec![vec![0.0; mb]; ch];
            }
            strip.scratch.resize(mb, 0.0);
            for buffer in [&mut strip.pre, &mut strip.clipbuf, &mut strip.outbuf, &mut strip.sendbuf] {
                buffer.resize_with(ch, || vec![0.0; mb]);
                for channel in buffer.iter_mut() {
                    channel.resize(mb, 0.0);
                }
            }
            strip.send_align.resize_with(t.mixer.sends.len(), DelayLine::default);
            while strip.plugins.len() > t.mixer.inserts.len() {
                let p = strip.plugins.pop().flatten();
                cx.retire(p);
            }
            strip.plugins.resize_with(t.mixer.inserts.len(), || None);
            for (idx, (slot, ins)) in strip.plugins.iter_mut().zip(t.mixer.inserts.iter()).enumerate() {
                match ins {
                    Some(i) if slot.as_ref().is_none_or(|p| p.id != i.plugin || p.ch != ch) || cx.waiting(t.id, idx) => {
                        let old = slot.take();
                        cx.retire(old);
                        *slot = cx.make(t.id, idx, i, ch);
                    }
                    None => {
                        let old = slot.take();
                        cx.retire(old);
                    }
                    _ => {}
                }
            }
            let want = t.instrument.as_ref();
            let ich = ch.max(2);
            strip.instrumentbuf.resize_with(ich, || vec![0.0; 1]);
            if strip.instrument.as_ref().map(|p| (p.id.as_str(), p.ch)) != want.map(|i| (i.plugin.as_str(), ich))
                || (want.is_some() && cx.waiting(t.id, INSTRUMENT_SLOT))
            {
                let old = strip.instrument.take();
                cx.retire(old);
                strip.instrument = want.and_then(|i| cx.make(t.id, INSTRUMENT_SLOT, i, ich));
                strip.sample = None;
                strip.pad_samples.fill(None);
            }
            sync_sample(strip, want, s);
            sync_pad_samples(strip, want, s);
            strip.pad_effects.sync(&mut cx, t, ich);
            strip.clip_fx.retain(|id, _| t.clips().iter().any(|clip| clip.id.0 == *id));
            for clip in t.clips() {
                if let Some(params) = clip_fx_params(s, clip.id.0) {
                    strip.clip_fx.entry(clip.id.0).or_insert_with(|| ClipFx::new(self.sample_rate, ch)).configure(params);
                }
            }
            for (slot, insert) in strip.plugins.iter_mut().zip(&t.mixer.inserts) {
                if let (Some(slot), Some(insert)) = (slot, insert) { apply_values(slot, insert, |_, value| value); }
            }
            if let (Some(slot), Some(insert)) = (&mut strip.instrument, &t.instrument) { apply_values(slot, insert, |_, value| value); }
        }
        // Instances nobody claimed (the session changed again before they arrived).
        let leftovers: Vec<(TrackId, usize)> = cx.adopt.keys().copied().collect();
        for k in leftovers {
            if let Some(p) = cx.adopt.remove(&k) {
                cx.retired.push(p.plugin);
            }
        }
        if !self.external {
            self.retired.clear();
        }
        for b in &s.busses {
            let n = b.format.channels().clamp(1, MAX_CHANNELS);
            let bus = self.busses.entry(b.id).or_insert_with(|| BusBuf { fmt: b.format, buf: Vec::new(), arrival: 0, master_latency: 0, master_processed: false });
            bus.fmt = b.format;
            if bus.buf.len() != n {
                bus.buf = vec![vec![0.0; mb]; n];
            }
        }
        self.busses.retain(|id, _| s.bus(*id).is_some());
        let planned = self.strips.values().map(|strip| {
            strip.plugins.iter().flatten().map(|slot| slot.plugin.latency().min(MAX_LATENCY)).sum::<usize>()
                .saturating_add(strip.instrument.as_ref().map_or(0, |slot| slot.plugin.latency().min(MAX_LATENCY)))
                .saturating_add(strip.pad_effects.latency)
        }).fold(8192usize, usize::saturating_add).min(1 << 24);
        let width = s.tracks.iter().filter_map(|track| self.strips.get(&track.id).map(|strip| (track, strip))).map(|(track, strip)| {
            strip.buf.len().saturating_mul(2usize.saturating_add(track.mixer.sends.iter().flatten().count())
                .saturating_add(if strip.pad_effects.enabled { 32 } else { 0 }))
                .saturating_add(2usize.saturating_mul(strip.plugins.iter().flatten().chain(strip.instrument.iter()).filter(|slot| slot.plugin.has_sidechain()).count()))
        }).fold(0usize, usize::saturating_add).max(1);
        let budget = planned.min((1usize << 24) / width).max(1);
        for track in &s.tracks {
            if let Some(strip) = self.strips.get_mut(&track.id) {
                strip.out_extra.reserve(budget, strip.buf.len());
                strip.input_align.reserve(budget, strip.buf.len());
                for slot in strip.plugins.iter_mut().flatten().chain(strip.instrument.iter_mut()).filter(|slot| slot.plugin.has_sidechain()) { slot.key_delay.reserve(budget, 2); }
                strip.pad_effects.reserve(budget);
                for (delay, send) in strip.send_align.iter_mut().zip(&track.mixer.sends) {
                    if send.is_some() { delay.reserve(budget, strip.buf.len()); }
                }
            }
        }
    }

    /// Re-syncs plugin instances and the routing order when the session's structure changed
    /// since the last sync (or instances were adopted). `render` calls it; a realtime host may
    /// also call it right after swapping sessions so slots are filled before playback starts.
    pub fn ensure_synced(&mut self, s: &Session) {
        let key = (structure_fingerprint(s), s.tracks.len(), s.busses.len());
        if key != self.synced {
            if on_audio_thread() { self.preparation_required = true; return; }
            self.sync(s);
            self.order = processing_order(s);
            self.path_latency.resize(s.tracks.len(), 0);
            self.synced = key;
        }
        self.preparation_required = false;
    }

    /// Render `frames` (≤ max_block) samples starting at `pos` into `out` (≥ 2 channels).
    pub fn audition(&mut self, session: &Session, track: TrackId, note: u8) -> usize {
        if self.monitor_only && self.audition_track.is_some_and(|previous| previous != track) {
            self.end_audition();
        }
        self.ensure_synced(session);
        if self.preparation_required { return 0; }
        let Some(model) = session.track(track) else { return 0 };
        let Some(instrument) = model.instrument.as_ref() else { return 0 };
        if !instrument.active || instrument.bypass {
            return 0;
        }
        let Some(strip) = self.strips.get_mut(&track) else { return 0 };
        strip.pad_effects.prepare(model);
        let Some(slot) = strip.instrument.as_mut() else { return 0 };
        apply_params(slot, instrument, model, INSTRUMENT_SLOT, 0);
        let mut frames = slot.plugin.note_tail_samples(note);
        if instrument.plugin != "drum_rack" {
            frames = frames.max((session.sample_rate.as_f64() * 2.0) as usize);
        }
        frames = frames.saturating_add(strip.pad_effects.tail(instrument, note));
        slot.plugin.note_on(0, note, 127);
        for (index, (effect, insert)) in strip.plugins.iter_mut().zip(&model.mixer.inserts).enumerate() {
            if let (Some(effect), Some(insert)) = (effect, insert)
                && insert.active && !insert.bypass && !effect.failed
            {
                apply_params(effect, insert, model, index, 0);
                frames = frames.saturating_add(effect.plugin.tail_samples());
            }
        }
        self.audition_track = Some(track);
        frames.max(self.max_block)
    }

    pub fn end_audition(&mut self) {
        if let Some(track) = self.audition_track.take()
            && let Some(strip) = self.strips.get_mut(&track)
        {
            if let Some(slot) = strip.instrument.as_mut() { slot.plugin.reset(); }
            strip.pad_effects.reset();
        }
    }

    pub fn render(&mut self, s: &Session, pos: Samples, frames: usize, out: &mut [Vec<f32>]) {
        let frames = frames.min(self.max_block);
        if pos != self.last_end && !self.monitor_only {
            // Seek: silence held notes and ringing plugins.
            for st in self.strips.values_mut() {
                if let Some(i) = &mut st.instrument {
                    i.plugin.all_notes_off();
                }
                st.held.clear();
                st.chase = true;
            }
        }
        self.last_end = pos.saturating_add(frames as i64);
        self.ensure_synced(s);
        if self.preparation_required {
            for channel in out { channel.iter_mut().take(frames).for_each(|sample| *sample = 0.0); }
            return;
        }
        for meter in self.meters.values_mut() {
            meter.peak = [0.0; 2];
            meter.peaks.fill(0.0);
            meter.gain_reduction_db = 0.0;
        }
        for b in self.busses.values_mut().chain(self.hardware.values_mut()) {
            for c in b.buf.iter_mut() {
                c.iter_mut().take(frames).for_each(|x| *x = 0.0);
            }
        }
        for c in &mut self.main {
            c.iter_mut().take(frames).for_each(|x| *x = 0.0);
        }
        let any_solo = s.tracks.iter().any(|t| t.mixer.solo && !t.inactive);
        let order = std::mem::take(&mut self.order);
        let live = |t: &Track| !(t.kind == TrackKind::Master || t.inactive || t.kind == TrackKind::Vca);
        let is_aux = |t: &Track| deferred_track(s, t);
        // Phase 1: independent strips (audio, instrument, MIDI) in parallel.
        let mut work = std::mem::take(&mut self.work);
        work.clear();
        for &i in &order {
            let Some(t) = s.tracks.get(i).filter(|t| live(t) && !is_aux(t)) else { continue };
            if let Some(st) = self.strips.get_mut(&t.id) {
                work.push((i, std::mem::replace(st, Strip::new())));
            }
        }
        for (_, st) in work.iter_mut() {
            if st.scratch.len() < self.max_block {
                st.scratch.resize(self.max_block, 0.0);
            }
        }
        let busses = std::mem::take(&mut self.busses);
        let live_in = LiveInput { input: &self.input, monitor_only: self.monitor_only, recording: self.recording, audition_track: self.audition_track };
        run_strips(&mut work, |(i, st)| {
            if let Some(t) = s.tracks.get(*i) {
                process_strip(s, t, st, &busses, &live_in, pos, frames, any_solo);
            }
        });
        self.busses = busses;
        let pdc = s.edit.delay_compensation;
        self.path_latency.fill(0);
        for bus in self.busses.values_mut().chain(self.hardware.values_mut()) {
            bus.arrival = 0;
            bus.master_latency = 0;
            bus.master_processed = false;
        }
        for (i, st) in &work {
            if let Some(latency) = self.path_latency.get_mut(*i) {
                *latency = if pdc { st.latency } else { 0 };
            }
        }
        let mut master_latency = 0usize;
        for (i, t) in s.tracks.iter().enumerate().filter(|(_, t)| !t.inactive && (is_aux(t) || t.kind == TrackKind::Master)) {
            if let Some(st) = self.strips.get_mut(&t.id) {
                note_insert_latency(t, st, pos);
                let latency = if pdc { st.latency } else { 0 };
                if t.kind == TrackKind::Master {
                    match &t.mixer.output {
                        Route::Main => master_latency = master_latency.saturating_add(latency),
                        Route::Bus(id) => {
                            if let Some(bus) = self.busses.get_mut(id) { bus.master_latency = bus.master_latency.saturating_add(latency); }
                        }
                        Route::Hardware(name) if name == &self.main_path => master_latency = master_latency.saturating_add(latency),
                        Route::Hardware(name) => { if let Some(bus) = self.hardware.get_mut(name) { bus.master_latency = bus.master_latency.saturating_add(latency); } }
                        _ => {}
                    }
                } else if let Some(value) = self.path_latency.get_mut(i) {
                    *value = latency;
                }
            }
        }
        self.track_latency = if pdc { work.iter().map(|(_, st)| st.latency).max().unwrap_or(0) } else { 0 };
        self.main_arrival = 0;
        let extra_outputs = s.edit.values.range::<str, _>((Bound::Included("plugin_output."), Bound::Unbounded)).next().is_some_and(|(key, _)| key.starts_with("plugin_output."));
        for &i in &order {
            let Some(t) = s.tracks.get(i).filter(|t| live(t)) else { continue };
            let input = if is_aux(t) {
                match &t.mixer.input {
                    Route::Bus(bus) => self.busses.get(bus).map_or(0, |bus| bus.arrival.saturating_add(bus.master_latency)),
                    _ => 0,
                }
            } else {
                0
            };
            let key_arrival = (0..=soundcraft_model::INSERT_SLOTS).filter_map(|slot| plugin_sidechain(s, t.id, slot)).filter_map(|bus| self.busses.get(&bus)).map(|bus| bus.arrival.saturating_add(bus.master_latency)).max().unwrap_or(0);
            let padding = key_arrival.saturating_sub(input);
            if let Some(strip) = self.strips.get_mut(&t.id) { strip.input_align.set(padding, strip.buf.len()); }
            let input = input.max(key_arrival);
            let Some(arrival) = self.path_latency.get_mut(i) else { continue };
            *arrival = input.saturating_add(*arrival);
            for route in std::iter::once(&t.mixer.output).chain(t.mixer.sends.iter().flatten().map(|send| &send.target)) {
                match route {
                    Route::Main => self.main_arrival = self.main_arrival.max(*arrival),
                    Route::Bus(bus) => {
                        if let Some(bus) = self.busses.get_mut(bus) {
                            bus.arrival = bus.arrival.max(*arrival);
                        }
                    }
                    Route::Hardware(name) if name == &self.main_path => self.main_arrival = self.main_arrival.max(*arrival),
                    Route::Hardware(name) => { if let Some(bus) = self.hardware.get_mut(name) { bus.arrival = bus.arrival.max(*arrival); } }
                    _ => {}
                }
            }
            if extra_outputs {
                for slot in 0..=soundcraft_model::INSERT_SLOTS {
                    for output in 1..16 {
                        if let Some(bus) = plugin_output(s, t.id, slot, output).and_then(|bus| self.busses.get_mut(&bus)) { bus.arrival = bus.arrival.max(*arrival); }
                    }
                }
            }
        }
        self.latency = self.main_arrival.saturating_add(master_latency);
        for (i, st) in &mut work {
            st.arrival = self.path_latency.get(*i).copied().unwrap_or(0);
        }
        for (i, st) in work.iter_mut() {
            if let Some(t) = s.tracks.get(*i) {
                self.route_strip(s, t, st, pos, frames);
            }
        }
        for (i, st) in work.drain(..) {
            if let Some(t) = s.tracks.get(i)
                && let Some(destination) = self.strips.get_mut(&t.id)
            {
                *destination = st;
            }
        }
        self.work = work;
        let is_aux = |t: &Track| deferred_track(s, t);
        // Phase 2: auxes in dependency order (they read busses).
        for &i in &order {
            let Some(t) = s.tracks.get(i).filter(|t| live(t) && is_aux(t)) else { continue };
            if let Route::Bus(bus) = &t.mixer.input { self.process_bus_masters(s, *bus, pos, frames); }
            for slot in 0..=soundcraft_model::INSERT_SLOTS { if let Some(bus) = plugin_sidechain(s, t.id, slot) { self.process_bus_masters(s, bus, pos, frames); } }
            let Some(st) = self.strips.get_mut(&t.id) else { continue };
            let mut st = std::mem::replace(st, Strip::new());
            if st.scratch.len() < self.max_block {
                st.scratch.resize(self.max_block, 0.0);
            }
            let live_in = LiveInput { input: &self.input, monitor_only: self.monitor_only, recording: self.recording, audition_track: self.audition_track };
            process_strip(s, t, &mut st, &self.busses, &live_in, pos, frames, any_solo);
            st.arrival = self.path_latency.get(i).copied().unwrap_or(0);
            self.route_strip(s, t, &mut st, pos, frames);
            if let Some(destination) = self.strips.get_mut(&t.id) { *destination = st; }
        }
        for bus in &s.busses { self.process_bus_masters(s, bus.id, pos, frames); }
        self.order = order;
        // Master faders process the main mix.
        let transport = transport_at(s, pos, !self.monitor_only, self.recording);
        for track in s.tracks.iter().filter(|track| track.kind == TrackKind::Master && !track.inactive && (track.mixer.output == Route::Main || matches!(&track.mixer.output, Route::Hardware(name) if name == &self.main_path))) {
            if let Some(strip) = self.strips.get_mut(&track.id) {
                process_master(s, track, strip, pos, frames, &transport, &mut self.main);
                if let Some(meter) = self.meters.get_mut(&track.id) {
                    meter.measure(&self.main, frames, 0.0);
                    meter.plugin_failures = strip.failures;
                }
            }
        }
        for path in s.outputs.iter().skip(1) {
            let Some(bus) = self.hardware.get_mut(&path.name) else { continue };
            for track in s.tracks.iter().filter(|track| track.kind == TrackKind::Master && !track.inactive && matches!(&track.mixer.output, Route::Hardware(name) if name == &path.name)) {
                if let Some(strip) = self.strips.get_mut(&track.id) {
                    process_master(s, track, strip, pos, frames, &transport, &mut bus.buf);
                    if let Some(meter) = self.meters.get_mut(&track.id) { meter.measure(&bus.buf, frames, 0.0); meter.plugin_failures = strip.failures; }
                }
            }
        }
        // Metronome: summed after the master fader, so it reaches the speakers without passing
        // through any track, send or insert. Only the playback engine sets `metronome`.
        // Not while monitoring only (transport stopped): the position does not advance there, so the
        // start of the same beat would repeat every block as a buzz.
        if self.metronome && !self.monitor_only && s.edit.click && (!s.edit.flag("click.only_during_record") || self.recording) {
            click::render(s, pos, frames, &mut self.main);
        }
        // Output: min(out.len(), main channels) channels; any further output channels are silent.
        for (c, o) in out.iter_mut().enumerate() {
            let src = self.main.get(c);
            for i in 0..frames {
                let v = src.and_then(|m| m.get(i)).copied().unwrap_or(0.0);
                if let Some(d) = o.get_mut(i) {
                    *d = if v.is_finite() { v } else { 0.0 };
                }
            }
        }
        self.main_meter.measure(&self.main, frames, 0.0);
    }

    pub fn flush_parameters(&mut self, session: &Session) {
        for track in &session.tracks {
            let Some(strip) = self.strips.get_mut(&track.id) else { continue };
            for (slot, insert) in strip.plugins.iter_mut().zip(&track.mixer.inserts) {
                if let (Some(slot), Some(insert)) = (slot, insert) && slot.id.starts_with("clap:") { apply_values(slot, insert, |_, value| value); slot.plugin.flush_parameters(); }
            }
            if let (Some(slot), Some(insert)) = (&mut strip.instrument, &track.instrument) && slot.id.starts_with("clap:") { apply_values(slot, insert, |_, value| value); slot.plugin.flush_parameters(); }
        }
    }

    pub fn render_device(&mut self, session: &Session, pos: Samples, frames: usize, out: &mut [Vec<f32>]) {
        self.render(session, pos, frames, out);
        if self.preparation_required { return; }
        let frames = frames.min(self.max_block);
        for channel in out.iter_mut() { channel.iter_mut().take(frames).for_each(|sample| *sample = 0.0); }
        let first = session.outputs.first().map_or(0, |path| usize::from(path.first_channel));
        for (index, channel) in self.main.iter().enumerate() {
            if let Some(destination) = out.get_mut(first.saturating_add(index)) {
                for (destination, sample) in destination.iter_mut().zip(channel).take(frames) { *destination += *sample; }
            }
        }
        for path in session.outputs.iter().skip(1) {
            if let Some(bus) = self.hardware.get(&path.name) {
                for (index, channel) in bus.buf.iter().enumerate() {
                    if let Some(destination) = out.get_mut(usize::from(path.first_channel).saturating_add(index)) {
                        for (destination, sample) in destination.iter_mut().zip(channel).take(frames) { *destination += *sample; }
                    }
                }
            }
        }
        for channel in out { for sample in channel.iter_mut().take(frames) { if !sample.is_finite() { *sample = 0.0; } } }
    }

    fn process_bus_masters(&mut self, session: &Session, id: BusId, pos: Samples, frames: usize) {
        let Some(bus) = self.busses.get_mut(&id) else { return };
        if std::mem::replace(&mut bus.master_processed, true) { return; }
        let transport = transport_at(session, pos, !self.monitor_only, self.recording);
        for track in session.tracks.iter().filter(|track| track.kind == TrackKind::Master && !track.inactive && track.mixer.output == Route::Bus(id)) {
            if let Some(strip) = self.strips.get_mut(&track.id) {
                process_master(session, track, strip, pos, frames, &transport, &mut bus.buf);
                if let Some(meter) = self.meters.get_mut(&track.id) {
                    meter.measure(&bus.buf, frames, 0.0);
                    meter.plugin_failures = strip.failures;
                }
            }
        }
    }

    fn bus_latency(&self, bus: BusId) -> usize {
        self.busses.get(&bus).map_or(0, |bus| bus.arrival.saturating_add(bus.master_latency))
    }

    /// Copy one rendered block of `bus` into `out`. A missing bus stays silent.
    fn copy_bus(&self, bus: BusId, frames: usize, out: &mut [Vec<f32>]) {
        for o in out.iter_mut() {
            for x in o.iter_mut().take(frames) {
                *x = 0.0;
            }
        }
        let Some(src) = self.busses.get(&bus) else { return };
        for (o, c) in out.iter_mut().zip(src.buf.iter()) {
            for i in 0..frames {
                let v = c.get(i).copied().unwrap_or(0.0);
                if let Some(d) = o.get_mut(i) {
                    *d = if v.is_finite() { v } else { 0.0 };
                }
            }
        }
    }

    /// Send, meter and pan a processed strip into the busses / main mix.
    fn route_strip(&mut self, session: &Session, t: &Track, strip: &mut Strip, pos: Samples, frames: usize) {
        let track_mute = automation_lane(t, &AutoParam::Mute);
        let vca_mute = t.mixer.vca.and_then(|id| session.tracks.iter().find(|track| track.id.0 == id && track.kind == TrackKind::Vca && !track.inactive)).and_then(|track| automation_lane(track, &AutoParam::Mute));
        for (address, plugin) in strip.plugins.iter().enumerate().map(|(address, plugin)| (address, plugin.as_ref())).chain(std::iter::once((t.instrument_insert_slot().unwrap_or(0), strip.instrument.as_ref()))) {
            let model = if t.instrument_insert_slot() == Some(address) { t.instrument.as_ref() } else { t.mixer.inserts.get(address).and_then(Option::as_ref) };
            if model.is_none_or(|insert| !insert.active || insert.bypass) { continue; }
            let Some(plugin) = plugin.filter(|plugin| !plugin.failed) else { continue };
            for (index, source) in plugin.outputs.iter().enumerate() {
                let Some(target) = plugin_output(session, t.id, address, index + 1).and_then(|bus| self.busses.get_mut(&bus)) else { continue };
                let matrix = build_matrix(ChannelFormat::for_channels(source.len()), source.len(), target.fmt, target.buf.len(), &PanSpec { stereo: [-1.0, 1.0], surround: None }, self.pan_law);
                for frame in 0..frames {
                    let at = pos.saturating_add(frame as i64);
                    let muted = strip.muted || track_mute.is_some_and(|lane| lane.value_at(at, 0.0) >= 0.5) || vca_mute.is_some_and(|lane| lane.value_at(at, 0.0) >= 0.5);
                    apply_matrix_span(source, frame..frame + 1, &mut target.buf, &matrix, if muted { 0.0 } else { 1.0 });
                }
            }
        }
        let m = self.meters.entry(t.id).or_default();
        m.measure(&strip.buf, frames, strip.gr);
        m.plugin_failures = strip.failures;
        let src_fmt = strip_format(t, strip.buf.len());
        let law = self.pan_law;
        for (i, snd) in t.mixer.sends.iter().enumerate() {
            let Some(snd) = snd else { continue };
            let (destination, destination_format, arrival) = match &snd.target {
                Route::Bus(bus) => { let Some(bus) = self.busses.get_mut(bus) else { continue }; (&mut bus.buf, bus.fmt, bus.arrival) }
                Route::Main => (&mut self.main, self.main_fmt, self.main_arrival),
                Route::Hardware(name) if name == &self.main_path => (&mut self.main, self.main_fmt, self.main_arrival),
                Route::Hardware(name) => { let Some(bus) = self.hardware.get_mut(name) else { continue }; (&mut bus.buf, bus.fmt, bus.arrival) }
                Route::None => continue,
            };
            let mut src = if snd.pre_fader { &strip.pre } else { &strip.buf };
            if let Some(delay) = strip.send_align.get_mut(i) {
                delay.set(arrival.saturating_sub(strip.arrival), src.len());
                copy_audio(src, &mut strip.sendbuf, frames);
                delay.process(&mut strip.sendbuf, frames);
                src = &strip.sendbuf;
            }
            let slot = u8::try_from(i).unwrap_or(u8::MAX);
            let level = automation_lane(t, &AutoParam::SendLevel(slot));
            let mute = automation_lane(t, &AutoParam::SendMute(slot));
            let pan = automation_lane(t, &AutoParam::SendPan(slot));
            let follow = if snd.follow_main_pan { automation_lane(t, &AutoParam::Pan(0)) } else { None };
            let animated = level.is_some() || mute.is_some() || pan.is_some() || follow.is_some() || track_mute.is_some() || vca_mute.is_some();
            let step = if animated { 1 } else { frames.max(1) };
            for start in (0..frames).step_by(step) {
                let at = pos.saturating_add(start as i64);
                let muted = strip.muted || track_mute.is_some_and(|lane| lane.value_at(at, 0.0) >= 0.5) || vca_mute.is_some_and(|lane| lane.value_at(at, 0.0) >= 0.5)
                    || mute.map_or(snd.mute, |lane| lane.value_at(at, if snd.mute { 1.0 } else { 0.0 }) >= 0.5);
                let gain = if muted { 0.0 } else { db_to_gain(level.map_or(snd.level_db, |lane| lane.value_at(at, snd.level_db))) };
                let base = if snd.follow_main_pan { pan_at(t, 0, at) } else { snd.pan };
                let value = pan.map_or(base, |lane| lane.value_at(at, base));
                let stereo = if src.len() == 1 { [value, 0.0] } else { [-1.0, 1.0] };
                let surround = snd.surround.as_ref().or(if snd.follow_main_pan { t.mixer.surround.as_ref() } else { None });
                let matrix = build_matrix(src_fmt, src.len(), destination_format, destination.len(), &PanSpec { stereo, surround }, law);
                apply_matrix_span(src, start..start.saturating_add(step).min(frames), destination, &matrix, gain);
            }
        }
        let delay = match &t.mixer.output {
            Route::Main => self.main_arrival.saturating_sub(strip.arrival),
            Route::Bus(bus) => self.busses.get(bus).map_or(0, |bus| bus.arrival.saturating_sub(strip.arrival)),
            Route::Hardware(name) if name == &self.main_path => self.main_arrival.saturating_sub(strip.arrival),
            Route::Hardware(name) => self.hardware.get(name).map_or(0, |bus| bus.arrival.saturating_sub(strip.arrival)),
            _ => 0,
        };
        strip.out_extra.set(delay, strip.buf.len());
        let src: &[Vec<f32>] = match &t.mixer.output {
            Route::Main | Route::Bus(_) | Route::Hardware(_) => {
                if strip.outbuf.len() != strip.buf.len() {
                    strip.outbuf = vec![Vec::new(); strip.buf.len()];
                }
                for (d, src) in strip.outbuf.iter_mut().zip(strip.buf.iter()) {
                    d.clear();
                    d.extend_from_slice(src.get(..frames).unwrap_or(&[]));
                }
                strip.out_extra.process(&mut strip.outbuf, frames);
                &strip.outbuf
            }
            _ => &strip.buf,
        };
        let (dst, dst_fmt) = match &t.mixer.output {
            Route::Main => (&mut self.main, self.main_fmt),
            Route::Bus(b) => match self.busses.get_mut(b) {
                Some(d) => (&mut d.buf, d.fmt),
                None => return,
            },
            Route::Hardware(name) if name == &self.main_path => (&mut self.main, self.main_fmt),
            Route::Hardware(name) => match self.hardware.get_mut(name) { Some(bus) => (&mut bus.buf, bus.fmt), None => return },
            Route::None => return,
        };
        let mut start = 0;
        while start < frames {
            let (at, end) = pan_segment(t, pos, start, frames);
            let spec = PanSpec { stereo: [pan_at(t, 0, at), pan_at(t, 1, at)], surround: t.mixer.surround.as_ref() };
            let m = build_matrix(src_fmt, src.len(), dst_fmt, dst.len(), &spec, law);
            apply_matrix_span(src, start..end, dst, &m, 1.0);
            start = end;
        }
    }
}

/// Source → trim → inserts → (pre-fader copy) → mute/fader for one strip. Independent of other
/// strips except that aux inputs read `busses`, so non-aux strips can run in parallel.
/// Live input routed to monitored tracks.
struct LiveInput<'a> {
    input: &'a [Vec<f32>],
    monitor_only: bool,
    recording: bool,
    audition_track: Option<TrackId>,
}

fn process_master(session: &Session, track: &Track, strip: &mut Strip, pos: Samples, frames: usize, transport: &Transport, audio: &mut [Vec<f32>]) {
    copy_audio(audio, &mut strip.buf, frames);
    let fader = FaderAutomation::new(track, None);
    for frame in 0..frames {
        let gain = fader.gain_at(pos.saturating_add(frame as i64));
        for channel in &mut strip.buf {
            if let Some(sample) = channel.get_mut(frame) { *sample *= gain; }
        }
    }
    for (address, insert) in track.mixer.inserts.iter().enumerate() {
        if let (Some(insert), Some(Some(slot))) = (insert, strip.plugins.get_mut(address))
            && insert.active && !insert.bypass && !slot.failed
        {
            process_insert(slot, insert, track, address, session, pos, transport, &mut strip.buf, frames, None);
            if contain_failure(slot, &mut strip.buf, frames) { strip.failures.record(address); }
        }
    }
    copy_audio(&strip.buf, audio, frames);
}

fn process_instrument(s: &Session, t: &Track, strip: &mut Strip, busses: &HashMap<BusId, BusBuf>, live: &LiveInput<'_>, pos: Samples, frames: usize) {
    if live.monitor_only && live.audition_track != Some(t.id) { return; }
    let transport = transport_at(s, pos, !live.monitor_only, live.recording);
    if let Some(inst) = strip.instrument.as_mut().filter(|i| !i.failed && t.instrument.as_ref().is_some_and(|insert| insert.active && !insert.bypass)) {
        if let Some(ins) = &t.instrument {
            apply_params(inst, ins, t, INSTRUMENT_SLOT, pos);
        }
        let address = t.instrument_insert_slot().unwrap_or(INSTRUMENT_SLOT);
        let sidechain = sidechain_input(s, t, address, busses);
        prepare_sidechain(inst, sidechain, frames);
        if t.instrument_slot.is_some() && has_plugin_automation(t, address) {
            if !live.monitor_only && std::mem::take(&mut strip.chase) { chase_controllers(s, t, pos, inst); }
            let mono = strip.buf.len() == 1;
            for frame in 0..frames {
                let at = pos.saturating_add(frame as i64);
                let transport = transport_at(s, at, !live.monitor_only, live.recording);
                if let Some(model) = &t.instrument { apply_params(inst, model, t, INSTRUMENT_SLOT, at); }
                inst.plugin.set_transport(&transport);
                if !live.monitor_only { schedule_notes(s, t, at, 1, inst, &mut strip.held); }
                if inst.id == "drum_rack" && strip.pad_effects.enabled {
                    if let Some(model) = &t.instrument {
                        strip.pad_effects.process(inst, model, &transport, &mut strip.instrumentbuf, 1, &mut strip.failures);
                    }
                } else {
                    for channel in &mut strip.instrumentbuf { channel.fill(0.0); }
                    inst.plugin.set_sidechain(if sidechain.is_some() { inst.key_audio.as_slice() } else { &[] }, frame, 1);
                    inst.plugin.process(&mut strip.instrumentbuf, 1);
                }
                capture_outputs(inst, frame, 1);
                for (index, channel) in strip.buf.iter_mut().enumerate() {
                    let sample = strip.instrumentbuf.get(index).and_then(|channel| channel.first()).copied().unwrap_or(0.0);
                    if let Some(destination) = channel.get_mut(frame) {
                        *destination = if mono {
                            0.5 * (sample + strip.instrumentbuf.get(1).and_then(|channel| channel.first()).copied().unwrap_or(0.0))
                        } else { sample };
                    }
                }
            }
        } else {
            inst.plugin.set_transport(&transport);
            if !live.monitor_only {
                if std::mem::take(&mut strip.chase) {
                    chase_controllers(s, t, pos, inst);
                }
                schedule_notes(s, t, pos, frames, inst, &mut strip.held);
            }
            if inst.id == "drum_rack" && strip.pad_effects.enabled {
                if let Some(model) = &t.instrument {
                    strip.pad_effects.process(inst, model, &transport, &mut strip.buf, frames, &mut strip.failures);
                }
            } else if strip.buf.len() >= 2 {
                inst.plugin.set_sidechain(if sidechain.is_some() { inst.key_audio.as_slice() } else { &[] }, 0, frames);
                inst.plugin.process(&mut strip.buf, frames);
            } else if let Some(c0) = strip.buf.first_mut() {
                let mut st = [std::mem::take(c0), std::mem::take(&mut strip.scratch)];
                inst.plugin.set_sidechain(if sidechain.is_some() { inst.key_audio.as_slice() } else { &[] }, 0, frames);
                inst.plugin.process(&mut st, frames);
                let [a, b] = st;
                *c0 = a;
                strip.scratch = b;
                for (x, y) in c0.iter_mut().zip(strip.scratch.iter()).take(frames) {
                    *x = 0.5 * (*x + *y);
                }
            }
        }
        if !(t.instrument_slot.is_some() && has_plugin_automation(t, address)) { capture_outputs(inst, 0, frames); }
        let trim = db_to_gain(t.mixer.trim_db) * if t.mixer.phase_invert { -1.0 } else { 1.0 };
        for channel in &mut strip.buf { for sample in channel.iter_mut().take(frames) { *sample *= trim; } }
        strip.input_align.process(&mut strip.buf, frames);
        if contain_failure(inst, &mut strip.buf, frames) {
            strip.failures.record(INSTRUMENT_SLOT);
        }
    }
}

fn process_strip(
    s: &Session,
    t: &Track,
    strip: &mut Strip,
    busses: &HashMap<BusId, BusBuf>,
    live: &LiveInput<'_>,
    pos: Samples,
    frames: usize,
    any_solo: bool,
) {
    for plugin in strip.plugins.iter_mut().flatten().chain(strip.instrument.iter_mut()) {
        for bus in &mut plugin.outputs { for channel in bus { channel.iter_mut().take(frames).for_each(|sample| *sample = 0.0); } }
    }
    for c in strip.buf.iter_mut() {
        c.iter_mut().take(frames).for_each(|x| *x = 0.0);
    }
    let transport = transport_at(s, pos, !live.monitor_only, live.recording);
    if strip.pad_effects.enabled { strip.pad_effects.prepare(t); }
    match t.kind {
        TrackKind::Audio if !live.input.is_empty() && t.mixer.monitors_input(live.recording, !live.monitor_only, t.clips().iter().any(|clip| !clip.muted && clip.is_audio() && clip.range().overlaps(&Range::new(pos, pos.saturating_add(frames as i64))))) => {
            // Input monitoring: the track hears its hardware input instead of its clips.
            if let Some(first) = t.mixer.input.hardware_input_start()
                && first.checked_add(t.channels()).is_some_and(|end| end <= live.input.len())
            {
                for (k, dst) in strip.buf.iter_mut().enumerate() {
                    if let Some(src) = live.input.get(first.saturating_add(k)) {
                        for (d, x) in dst.iter_mut().zip(src.iter()).take(frames) {
                            *d = *x;
                        }
                    }
                }
            }
        }
        TrackKind::Audio if live.monitor_only => {}
        TrackKind::Instrument | TrackKind::Midi if live.monitor_only && live.audition_track != Some(t.id) => {}
        TrackKind::Audio => {
            let block = Range { start: pos, end: pos.saturating_add(frames as i64) };
            for clip in t.clips() {
                if clip.muted || !clip.is_audio() || !clip.range().overlaps(&block) {
                    continue;
                }
                match clip_fx_params(s, clip.id.0) {
                    None => render_clip(s, clip, pos, frames, &mut strip.buf, &mut strip.scratch),
                    Some(params) => {
                        let nch = strip.buf.len();
                        if strip.clipbuf.len() != nch || strip.clipbuf.first().map_or(0, Vec::len) < frames {
                            strip.clipbuf = vec![vec![0.0; frames.max(strip.scratch.len())]; nch];
                        }
                        for c in strip.clipbuf.iter_mut() {
                            c.iter_mut().take(frames).for_each(|x| *x = 0.0);
                        }
                        render_clip(s, clip, pos, frames, &mut strip.clipbuf, &mut strip.scratch);
                        let fx = strip.clip_fx.entry(clip.id.0).or_insert_with(|| ClipFx::new(s.sample_rate.as_f64() as f32, nch));
                        fx.configure(params);
                        fx.process(&mut strip.clipbuf, frames);
                        for (d, c) in strip.buf.iter_mut().zip(strip.clipbuf.iter()) {
                            for (x, y) in d.iter_mut().zip(c.iter()).take(frames) {
                                *x += *y;
                            }
                        }
                    }
                }
            }
        }
        TrackKind::Aux | TrackKind::Folder if t.mixer.input.hardware_input_start().is_some() => {
            if let Some(first) = t.mixer.input.hardware_input_start() {
                for (index, destination) in strip.buf.iter_mut().enumerate() {
                    if let Some(source) = live.input.get(first.saturating_add(index)) {
                        for (destination, sample) in destination.iter_mut().zip(source).take(frames) { *destination = *sample; }
                    }
                }
            }
        }
        TrackKind::Aux | TrackKind::Folder => {
            if let Route::Bus(b) = &t.mixer.input
                && let Some(src) = busses.get(b)
            {
                let (ns, nd) = (src.buf.len(), strip.buf.len());
                let dst_fmt = strip_format(t, nd);
                let m = if src.fmt == dst_fmt && ns == nd {
                    identity_matrix(ns)
                } else if ns == 1 && nd == 2 {
                    // A mono bus feeds both sides of a stereo aux.
                    let mut m = [[0.0; MAX_CHANNELS]; MAX_CHANNELS];
                    m[0][0] = 1.0;
                    m[0][1] = 1.0;
                    m
                } else {
                    let stereo = if ns == 1 { [0.0, 0.0] } else { [-1.0, 1.0] };
                    build_matrix(src.fmt, ns, dst_fmt, nd, &PanSpec { stereo, surround: None }, PanLaw::Minus3)
                };
                apply_matrix(&src.buf, frames, &mut strip.buf, &m, 1.0);
            }
        }

        _ => {}
    }
    let instrument_at = matches!(t.kind, TrackKind::Instrument | TrackKind::Midi).then(|| t.instrument_insert_slot().unwrap_or(0));
    if instrument_at.is_none() { strip.input_align.process(&mut strip.buf, frames); }
    let trim = db_to_gain(t.mixer.trim_db) * if t.mixer.phase_invert { -1.0 } else { 1.0 };
    if (trim - 1.0).abs() > f32::EPSILON {
        for c in strip.buf.iter_mut() {
            c.iter_mut().take(frames).for_each(|x| *x *= trim);
        }
    }
    let mut gr = 0.0f32;
    let mut latency = strip.pad_effects.latency.saturating_add(instrument_latency(t, strip));
    for (i, ins) in t.mixer.inserts.iter().enumerate() {
        if instrument_at == Some(i) { process_instrument(s, t, strip, busses, live, pos, frames); }
        let (Some(ins), Some(Some(slot))) = (ins, strip.plugins.get_mut(i)) else { continue };
        if !ins.active || ins.bypass || slot.failed {
            continue;
        }
        process_insert(slot, ins, t, i, s, pos, &transport, &mut strip.buf, frames, sidechain_input(s, t, i, busses));
        if contain_failure(slot, &mut strip.buf, frames) {
            strip.failures.record(i);
            continue;
        }
        latency = latency.saturating_add(slot.plugin.latency());
        if gr == 0.0 {
            gr = slot.plugin.gain_reduction_db();
        }
    }
    if instrument_at == Some(t.mixer.inserts.len()) { process_instrument(s, t, strip, busses, live, pos, frames); }
    strip.gr = gr;
    strip.latency = latency.min(MAX_LATENCY);
    let soloed_out = any_solo && !t.mixer.solo && !t.mixer.solo_safe && !strip.solo_audible;
    let vca = t.mixer.vca.and_then(|id| s.tracks.iter().find(|track| track.id.0 == id && track.kind == TrackKind::Vca && !track.inactive));
    strip.muted = (t.mixer.mute && automation_lane(t, &AutoParam::Mute).is_none()) || soloed_out || vca.is_some_and(|vca| vca.mixer.mute && automation_lane(vca, &AutoParam::Mute).is_none());
    if t.mixer.sends.iter().flatten().any(|send| send.pre_fader) {
        copy_audio(&strip.buf, &mut strip.pre, frames);
    }
    let fader = FaderAutomation::new(t, vca);
    for i in 0..frames {
        let gain = if strip.muted { 0.0 } else { fader.gain_at(pos.saturating_add(i as i64)) };
        for channel in &mut strip.buf {
            if let Some(sample) = channel.get_mut(i) {
                *sample *= gain;
            }
        }
    }
}

/// Silences a block the plugin filled with NaN or infinity and takes the plugin out until the
/// next [`MixEngine::reset`]. True then.
fn contain_failure(slot: &mut PluginSlot, buf: &mut [Vec<f32>], frames: usize) -> bool {
    // A branch-free fold vectorizes; `all` runs about 8 times slower here.
    if buf.iter().all(|c| c.get(..frames).unwrap_or(c).iter().fold(true, |ok, x| ok & x.is_finite())) {
        return false;
    }
    for c in buf.iter_mut() {
        c.iter_mut().take(frames).for_each(|x| *x = 0.0);
    }
    slot.failed = true;
    true
}

/// Clip-effect parameters of a clip, or None when it has none or they are bypassed.
fn clip_fx_params(s: &Session, clip: u64) -> Option<impl Iterator<Item = (&str, f32)> + Clone> {
    if s.edit.values.is_empty() || Key::new(format_args!("clip_fx.bypass.{clip}")).is_none_or(|k| s.edit.flag(k.as_str())) {
        return None;
    }
    let pre = Key::new(format_args!("clip_fx.{clip}."))?;
    let mut params = s
        .edit
        .values
        .range::<str, _>((Bound::Included(pre.as_str()), Bound::Unbounded))
        .take_while(move |(k, _)| k.starts_with(pre.as_str()))
        .map(move |(k, v)| (k.get(pre.len..).unwrap_or(""), *v as f32))
        .peekable();
    params.peek()?;
    Some(params)
}

/// A short key formatted on the stack: lookups made on the audio thread must not allocate.
#[derive(Clone, Copy)]
struct Key {
    buf: [u8; 64],
    len: usize,
}

impl Key {
    /// None when the key doesn't fit.
    fn new(args: std::fmt::Arguments<'_>) -> Option<Key> {
        let mut k = Key { buf: [0; 64], len: 0 };
        std::fmt::Write::write_fmt(&mut k, args).ok()?;
        Some(k)
    }

    fn as_str(&self) -> &str {
        self.buf.get(..self.len).and_then(|b| std::str::from_utf8(b).ok()).unwrap_or("")
    }
}

impl std::fmt::Write for Key {
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        let end = self.len.checked_add(s.len()).ok_or(std::fmt::Error)?;
        self.buf.get_mut(self.len..end).ok_or(std::fmt::Error)?.copy_from_slice(s.as_bytes());
        self.len = end;
        Ok(())
    }
}

impl ClipFx {
    fn new(sr: f32, ch: usize) -> ClipFx {
        ClipFx { eq: None, comp: None, gain_db: 0.0, sr, ch }
    }
    fn make(&self, id: &str) -> Option<Box<dyn Plugin>> {
        soundcraft_dsp::create(id).map(|mut p| {
            p.prepare(self.sr, 16_384, self.ch.max(1));
            p
        })
    }
    /// Modules exist only when one of their parameters is set.
    fn configure<'a>(&mut self, params: impl Iterator<Item = (&'a str, f32)> + Clone) {
        self.gain_db = 0.0;
        let has_eq = params.clone().any(|(k, _)| k.starts_with("eq."));
        let has_comp = params.clone().any(|(k, _)| k.starts_with("comp."));
        if has_eq && self.eq.is_none() {
            self.eq = self.make("eq_7band");
        } else if !has_eq {
            self.eq = None;
        }
        if has_comp && self.comp.is_none() {
            self.comp = self.make("compressor");
        } else if !has_comp {
            self.comp = None;
        }
        for (k, v) in params {
            if let Some(p) = k.strip_prefix("eq.") {
                if let Some(eq) = &mut self.eq
                    && eq.param(p) != Some(v)
                {
                    eq.set_param(p, v);
                }
            } else if let Some(p) = k.strip_prefix("comp.") {
                if let Some(c) = &mut self.comp
                    && c.param(p) != Some(v)
                {
                    c.set_param(p, v);
                }
            } else if k == "gain" {
                self.gain_db = v;
            }
        }
    }
    fn process(&mut self, io: &mut [Vec<f32>], frames: usize) {
        if let Some(eq) = &mut self.eq {
            eq.process(io, frames);
        }
        if let Some(c) = &mut self.comp {
            c.process(io, frames);
        }
        if self.gain_db.abs() > 1e-6 {
            let g = db_to_gain(self.gain_db);
            for ch in io.iter_mut() {
                ch.iter_mut().take(frames).for_each(|x| *x *= g);
            }
        }
    }
}

/// Hash of everything `sync`/`processing_order` depend on (tracks, kinds, routing, plugins, sends).
pub fn structure_fingerprint(s: &Session) -> usize {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    for path in &s.outputs { path.name.hash(&mut h); path.first_channel.hash(&mut h); path.format.hash(&mut h); }
    for (key, value) in &s.edit.values { if key.starts_with("plugin_sidechain.") || key.starts_with("plugin_output.") { key.hash(&mut h); value.to_bits().hash(&mut h); } }
    for t in &s.tracks {
        t.instrument_slot.hash(&mut h);
        t.id.hash(&mut h);
        t.kind.hash(&mut h);
        t.format.hash(&mut h);
        t.inactive.hash(&mut h);
        t.mixer.solo.hash(&mut h);
        t.mixer.solo_safe.hash(&mut h);
        t.mixer.inserts.len().hash(&mut h);
        t.mixer.input.hash(&mut h);
        t.mixer.output.hash(&mut h);
        for i in &t.mixer.inserts {
            i.as_ref().map(|x| x.plugin.as_str()).hash(&mut h);
            if let Some(insert) = i {
                for (parameter, value) in &insert.params { parameter.hash(&mut h); value.to_bits().hash(&mut h); }
            }
        }
        for send in &t.mixer.sends {
            send.as_ref().map(|send| &send.target).hash(&mut h);
        }
        t.instrument.as_ref().map(|x| x.plugin.as_str()).hash(&mut h);
        if let Some(instrument) = &t.instrument {
            for (parameter, value) in &instrument.params { parameter.hash(&mut h); value.to_bits().hash(&mut h); }
            for (note, slots) in &instrument.pad_effects {
                note.hash(&mut h);
                for slot in slots {
                    slot.as_ref().map(|insert| insert.plugin.as_str()).hash(&mut h);
                    if let Some(insert) = slot {
                        for (parameter, value) in &insert.params { parameter.hash(&mut h); value.to_bits().hash(&mut h); }
                    }
                }
            }
            for (note, source) in &instrument.pad_samples {
                note.hash(&mut h);
                source.hash(&mut h);
                s.pool.get(*source).map(|audio| Arc::as_ptr(audio) as usize).hash(&mut h);
            }
        }
        let sample = t.instrument.as_ref().and_then(|x| x.sample);
        sample.hash(&mut h);
        // Which decoded audio it is, so new audio under the same id (another session) re-syncs.
        sample.and_then(|id| s.pool.get(id)).map(|a| Arc::as_ptr(a) as usize).hash(&mut h);
        for clip in t.clips() { clip.id.hash(&mut h); }
    }
    for b in &s.busses {
        b.id.hash(&mut h);
        b.format.hash(&mut h);
    }
    s.main_format().hash(&mut h);
    for (parameter, value) in &s.edit.values {
        if parameter.starts_with("clip_fx.") { parameter.hash(&mut h); value.to_bits().hash(&mut h); }
    }
    for flag in &s.edit.flags {
        if flag.starts_with("clip_fx.bypass.") { flag.hash(&mut h); }
    }
    h.finish() as usize
}

std::thread_local! {
    static AUDIO_THREAD: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Mark the calling thread as the realtime audio thread (`soundcraft_playback`'s cpal callbacks
/// do, every call: one thread-local store). Strips [`MixEngine::render`] hands to worker threads
/// count as the audio thread while they render for it. Code that might run there asks
/// [`on_audio_thread`] before doing anything that blocks; the desktop app's logger does, so a
/// `log::` record from the audio thread never takes a lock or touches a file.
pub fn mark_audio_thread() {
    AUDIO_THREAD.set(true);
}

/// True on the thread [`mark_audio_thread`] marked, and on a worker while it renders strips for
/// it. Lock-free and allocation-free.
pub fn on_audio_thread() -> bool {
    AUDIO_THREAD.get()
}

/// Run `f` on this thread as (or as not) the audio thread, then restore the thread's own mark
/// (also when `f` unwinds): a pool worker renders for realtime playback and offline bounces alike.
#[cfg(not(target_arch = "wasm32"))]
fn as_audio_thread(audio: bool, f: impl FnOnce()) {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            AUDIO_THREAD.set(self.0);
        }
    }
    let _restore = Restore(AUDIO_THREAD.replace(audio));
    f();
}

/// Process strips, in parallel on native targets when there are enough of them.
#[cfg(not(target_arch = "wasm32"))]
fn run_strips<T: Send>(work: &mut [T], f: impl Fn(&mut T) + Sync + Send) {
    use rayon::prelude::*;
    if work.len() >= 4 && !on_audio_thread() {
        // The workers render on behalf of this thread: on the audio thread, they are it too.
        let audio = on_audio_thread();
        work.par_iter_mut().for_each(|w| as_audio_thread(audio, || f(w)));
    } else {
        work.iter_mut().for_each(f);
    }
}

#[cfg(target_arch = "wasm32")]
fn run_strips<T: Send>(work: &mut [T], f: impl Fn(&mut T) + Sync + Send) {
    work.iter_mut().for_each(f);
}

fn strip_channels(t: &Track, session: &Session, main_ch: usize) -> usize {
    match t.kind {
        TrackKind::Master => match &t.mixer.output {
            Route::Bus(bus) => session.bus(*bus).map_or(main_ch, |bus| bus.format.channels().clamp(1, MAX_CHANNELS)),
            Route::Hardware(name) => session.outputs.iter().find(|path| &path.name == name).map_or(main_ch, |path| path.format.channels().clamp(1, MAX_CHANNELS)),
            _ => main_ch,
        },
        TrackKind::Instrument => t.channels().clamp(2, MAX_CHANNELS),
        _ => t.channels().clamp(1, MAX_CHANNELS),
    }
}

/// The format a strip's buffer actually carries (a mono instrument renders in stereo).
fn strip_format(t: &Track, n: usize) -> ChannelFormat {
    if t.format.channels().min(MAX_CHANNELS) == n { t.format } else { ChannelFormat::for_channels(n) }
}

pub fn plugin_sidechain(session: &Session, track: TrackId, slot: usize) -> Option<BusId> {
    let key = Key::new(format_args!("plugin_sidechain.{}.{slot}", track.0))?;
    let value = *session.edit.values.get(key.as_str())?;
    if !value.is_finite() || value < 0.0 || value > 9_007_199_254_740_991.0 || value.fract() != 0.0 { return None; }
    Some(BusId(value as u64))
}

pub fn plugin_output(session: &Session, track: TrackId, slot: usize, bus: usize) -> Option<BusId> {
    let key = Key::new(format_args!("plugin_output.{}.{slot}.{bus}", track.0))?;
    let value = *session.edit.values.get(key.as_str())?;
    if !value.is_finite() || value < 0.0 || value > 9_007_199_254_740_991.0 || value.fract() != 0.0 { return None; }
    Some(BusId(value as u64))
}

fn deferred_track(session: &Session, track: &Track) -> bool {
    matches!(track.kind, TrackKind::Aux | TrackKind::Folder) || (0..=soundcraft_model::INSERT_SLOTS).any(|slot| plugin_sidechain(session, track.id, slot).is_some())
}

fn capture_outputs(slot: &mut PluginSlot, start: usize, frames: usize) {
    for (index, bus) in slot.outputs.iter_mut().enumerate() {
        let source = slot.plugin.output_bus(index + 1);
        for (channel, destination) in bus.iter_mut().enumerate() {
            for frame in 0..frames {
                if let Some(destination) = destination.get_mut(start.saturating_add(frame)) {
                    *destination = source.and_then(|bus| bus.get(channel)).and_then(|channel| channel.get(frame)).copied().filter(|value| value.is_finite()).unwrap_or(0.0);
                }
            }
        }
    }
}

fn processing_order(s: &Session) -> Vec<usize> {
    let is_aux = |t: &Track| !t.inactive && deferred_track(s, t);
    let mut order: Vec<usize> = s.tracks.iter().enumerate().filter(|(_, t)| !deferred_track(s, t)).map(|(i, _)| i).collect();
    let mut producers: HashMap<BusId, Vec<usize>> = HashMap::new();
    for (i, track) in s.tracks.iter().enumerate().filter(|(_, track)| is_aux(track)) {
        for route in std::iter::once(&track.mixer.output).chain(track.mixer.sends.iter().flatten().map(|send| &send.target)) {
            if let Route::Bus(bus) = route {
                let tracks = producers.entry(*bus).or_default();
                if !tracks.contains(&i) {
                    tracks.push(i);
                }
            }
        }
        for slot in 0..=soundcraft_model::INSERT_SLOTS {
            for output in 1..16 {
                if let Some(bus) = plugin_output(s, track.id, slot, output) {
                    let sources = producers.entry(bus).or_default();
                    if !sources.contains(&i) { sources.push(i); }
                }
            }
        }
    }
    let mut incoming = vec![0usize; s.tracks.len()];
    let mut outgoing = vec![Vec::new(); s.tracks.len()];
    let mut ready = std::collections::VecDeque::new();
    for (i, track) in s.tracks.iter().enumerate().filter(|(_, track)| is_aux(track)) {
        let mut inputs: Vec<BusId> = (0..=soundcraft_model::INSERT_SLOTS).filter_map(|slot| plugin_sidechain(s, track.id, slot)).collect();
        if let Route::Bus(bus) = &track.mixer.input { inputs.push(*bus); }
        inputs.sort(); inputs.dedup();
        for bus in inputs {
            if let Some(feeders) = producers.get(&bus) {
                for &feeder in feeders {
                    if let Some(edges) = outgoing.get_mut(feeder) {
                        if !edges.contains(&i) { edges.push(i); incoming[i] += 1; }
                    }
                }
            }
        }
        if incoming[i] == 0 {
            ready.push_back(i);
        }
    }
    while let Some(i) = ready.pop_front() {
        order.push(i);
        if let Some(edges) = outgoing.get(i) {
            for &consumer in edges {
                if let Some(count) = incoming.get_mut(consumer) {
                    *count = count.saturating_sub(1);
                    if *count == 0 {
                        ready.push_back(consumer);
                    }
                }
            }
        }
    }
    order
}

pub fn routing_diagnostics(session: &Session) -> Vec<(TrackId, &'static str)> {
    let order = processing_order(session);
    let mut issues = Vec::new();
    for (index, track) in session.tracks.iter().enumerate().filter(|(_, track)| !track.inactive) {
        if deferred_track(session, track) && !order.contains(&index) {
            issues.push((track.id, "routing cycle or dependency on a routing cycle"));
        }
        if matches!(&track.mixer.output, Route::Hardware(name) if !session.outputs.iter().any(|path| &path.name == name)) {
            issues.push((track.id, "output path is unavailable"));
        }
        for slot in 0..=soundcraft_model::INSERT_SLOTS {
            if plugin_sidechain(session, track.id, slot).is_some_and(|bus| session.bus(bus).is_none()) || (1..16).any(|output| plugin_output(session, track.id, slot, output).is_some_and(|bus| session.bus(bus).is_none())) { issues.push((track.id, "plugin route references a missing bus")); break; }
        }
        if std::iter::once(&track.mixer.input).chain(std::iter::once(&track.mixer.output))
            .chain(track.mixer.sends.iter().flatten().map(|send| &send.target))
            .any(|route| matches!(route, Route::Bus(bus) if session.bus(*bus).is_none()))
        {
            issues.push((track.id, "route references a missing bus"));
        }
    }
    issues
}

fn solo_audibility(session: &Session) -> std::collections::HashSet<TrackId> {
    let tracks = &session.tracks;
    let mut edges = vec![Vec::new(); tracks.len()];
    let mut reverse = vec![Vec::new(); tracks.len()];
    for (consumer, track) in tracks.iter().enumerate().filter(|(_, track)| !track.inactive && deferred_track(session, track)) {
        let mut inputs: Vec<BusId> = (0..=soundcraft_model::INSERT_SLOTS).filter_map(|slot| plugin_sidechain(session, track.id, slot)).collect();
        if let Route::Bus(bus) = &track.mixer.input { inputs.push(*bus); }
        for (producer, source) in tracks.iter().enumerate().filter(|(_, source)| !source.inactive) {
            let feeds = inputs.iter().any(|bus| source.mixer.output == Route::Bus(*bus) || source.mixer.sends.iter().flatten().any(|send| send.target == Route::Bus(*bus))
                || (0..=soundcraft_model::INSERT_SLOTS).any(|slot| (1..16).any(|output| plugin_output(session, source.id, slot, output) == Some(*bus))));
            if feeds {
                if let Some(list) = edges.get_mut(producer) { list.push(consumer); }
                if let Some(list) = reverse.get_mut(consumer) { list.push(producer); }
            }
        }
    }
    let seeds: Vec<_> = tracks.iter().enumerate().filter(|(_, track)| !track.inactive && track.mixer.solo).map(|(index, _)| index).collect();
    let mut audible = std::collections::HashSet::new();
    for graph in [&edges, &reverse] {
        let mut visited = vec![false; tracks.len()];
        let mut pending = seeds.clone();
        while let Some(index) = pending.pop() {
            let Some(seen) = visited.get_mut(index) else { continue };
            if std::mem::replace(seen, true) { continue; }
            if let Some(track) = tracks.get(index) { audible.insert(track.id); }
            if let Some(neighbours) = graph.get(index) { pending.extend(neighbours); }
        }
    }
    audible
}

/// Metronome: a short synthesized blip on every beat of the tempo map, accented on beat 1 of
/// each bar. Settings come from `setup.click_countoff` (`click.*` values).
mod click {
    use super::*;

    /// Blip length in seconds.
    const LEN_S: f64 = 0.03;

    pub fn render(s: &Session, pos: Samples, frames: usize, main: &mut [Vec<f32>]) {
        let sr = s.sample_rate;
        let rate = sr.as_f64();
        let len = (LEN_S * rate) as i64;
        let end = pos.saturating_add(frames as i64);
        let gain = f64::from(db_to_gain(s.edit.value("click.volume_db", -6.0).clamp(-60.0, 12.0) as f32));
        let accent = (note_hz(s.edit.value("click.accent_note", 84.0)), s.edit.value("click.accent_velocity", 127.0));
        let normal = (note_hz(s.edit.value("click.normal_note", 72.0)), s.edit.value("click.normal_velocity", 100.0));
        // Start one blip length early so a click that began in an earlier block still rings into this one.
        let t0 = s.tempo.samples_to_ticks(pos.saturating_sub(len), sr).max(0).saturating_sub(1);
        let mut tick = t0.saturating_sub(s.tempo.bar_beat_at_tick(t0).tick);
        // Blocks hold a few beats at most; the guard only protects against a malformed tempo map.
        for _ in 0..4096 {
            let at = s.tempo.tick_to_samples(tick, sr);
            if at >= end {
                break;
            }
            if at.saturating_add(len) > pos {
                let (hz, vel) = if s.tempo.bar_beat_at_tick(tick).beat == 1 { accent } else { normal };
                let amp = gain * (vel.clamp(1.0, 127.0) / 127.0);
                blip(main, at - pos, frames, hz, amp as f32, rate);
            }
            tick = tick.saturating_add(s.tempo.meter_at_tick(tick).ticks_per_beat());
        }
    }

    /// Adds one decaying sine blip whose first sample sits `rel` frames into the block (negative
    /// when it began before the block) to every channel.
    fn blip(main: &mut [Vec<f32>], rel: i64, frames: usize, hz: f64, amp: f32, rate: f64) {
        let len = (LEN_S * rate) as usize;
        let w = std::f64::consts::TAU * hz / rate;
        let first = usize::try_from(-rel).unwrap_or(0);
        for i in first..len {
            let Ok(at) = usize::try_from(rel + i as i64) else { continue };
            if at >= frames {
                break;
            }
            let env = (-6.0 * i as f64 / len as f64).exp() as f32;
            let v = ((w * i as f64).sin() as f32) * env * amp;
            for ch in main.iter_mut() {
                if let Some(d) = ch.get_mut(at) {
                    *d += v;
                }
            }
        }
    }

    /// Click pitch for a MIDI note setting (clamped to the MIDI range).
    fn note_hz(note: f64) -> f64 {
        soundcraft_dsp::midi_to_hz(note.clamp(0.0, 127.0))
    }
}

fn render_clip(s: &Session, clip: &Clip, pos: Samples, frames: usize, buf: &mut [Vec<f32>], _scratch: &mut [f32]) {
    let ClipContent::Audio { source, offset } = clip.content else { return };
    let block = Range { start: pos, end: pos.saturating_add(frames as i64) };
    let Some(intersection) = clip.range().intersect(&block) else { return };
    let Some(audio) = s.pool.get(source) else { return };
    let channels = audio.buffer.channels.len();
    if channels == 0 {
        return;
    }
    let stretch = if clip.stretch.is_finite() && clip.stretch > 0.0 { clip.stretch } else { 1.0 };
    let first = usize::try_from(intersection.start.saturating_sub(pos)).unwrap_or(0);
    let end = usize::try_from(intersection.end.saturating_sub(pos)).unwrap_or(0).min(frames);
    for frame in first..end {
        let relative = pos.saturating_add(frame as i64).saturating_sub(clip.start);
        let gain = clip.gain_at(relative);
        let source_position = offset as f64 + relative as f64 / stretch;
        let lower = source_position.floor();
        let fraction = (source_position - lower) as f32;
        for (channel, output) in buf.iter_mut().enumerate() {
            let Some(source) = audio.buffer.channels.get(channel % channels) else { continue };
            let sample = if (stretch - 1.0).abs() < 1e-9 {
                usize::try_from(offset.saturating_add(relative)).ok().and_then(|index| source.get(index)).copied().unwrap_or(0.0)
            } else {
                let read = |position: f64| {
                    if position >= 0.0 { source.get(position as usize).copied().unwrap_or(0.0) } else { 0.0 }
                };
                let a = read(lower);
                a + (read(lower + 1.0) - a) * fraction
            };
            if let Some(output) = output.get_mut(frame) {
                *output += sample * gain;
            }
        }
    }
}

/// The track's MIDI Track Offset (`midi.offset.<id>` in the edit values), in samples. Looked up
/// without formatting the key, since this runs on the audio thread every block.
fn midi_offset(s: &Session, t: &Track) -> i64 {
    const PREFIX: &str = "midi.offset.";
    s.edit
        .values
        .range::<str, _>((std::ops::Bound::Included(PREFIX), std::ops::Bound::Unbounded))
        .take_while(|(k, _)| k.starts_with(PREFIX))
        .find(|(k, _)| k.get(PREFIX.len()..).and_then(|id| id.parse::<u64>().ok()) == Some(t.id.0))
        .map(|(_, v)| *v)
        .filter(|v| v.is_finite())
        .map_or(0, |v| v as i64)
}

/// Send note on/offs and controllers for MIDI clips overlapping the block.
fn schedule_notes(s: &Session, t: &Track, pos: Samples, frames: usize, inst: &mut PluginSlot, held: &mut Vec<u8>) {
    let sr = s.sample_rate;
    // MIDI Track Offsets: the track's notes sound `offset` samples later (earlier if negative), so
    // the block looks that far back into the clips.
    let offset = midi_offset(s, t);
    let pos = pos.saturating_sub(offset);
    let end = pos.saturating_add(frames as i64);
    for clip in t.clips() {
        if clip.muted {
            continue;
        }
        let ClipContent::Midi { sequence } = &clip.content else { continue };
        if !clip.range().overlaps(&Range { start: pos, end }) {
            continue;
        }
        let base = s.tempo.samples_to_ticks(clip.start, sr);
        // MIDI Real-Time Properties (non-destructive velocity/transpose/duration/delay).
        let rtp = |name: &str, d: f64| Key::new(format_args!("rtp.{}.{name}", t.id.0)).map_or(d, |k| s.edit.value(k.as_str(), d));
        let (dv, dp, dur, delay) = if s.edit.values.is_empty() {
            (0i64, 0i64, 1.0f64, 0i64)
        } else {
            (
                rtp("velocity", 0.0).clamp(-127.0, 127.0) as i64,
                rtp("transpose", 0.0).clamp(-127.0, 127.0) as i64,
                rtp("duration", 100.0).clamp(1.0, 1000.0) / 100.0,
                rtp("delay", 0.0).clamp(-1e7, 1e7) as i64,
            )
        };
        for n0 in &sequence.notes {
            let mut n = *n0;
            n.velocity = (i64::from(n.velocity) + dv).clamp(1, 127) as u8;
            n.pitch = (i64::from(n.pitch) + dp).clamp(0, 127) as u8;
            n.length = ((n.length as f64 * dur) as i64).max(1);
            n.start = n.start.saturating_add(delay).max(0);
            let on = s.tempo.tick_to_samples(base.saturating_add(n.start), sr);
            let off = s.tempo.tick_to_samples(base.saturating_add(n.start).saturating_add(n.length), sr).min(clip.end());
            if on >= clip.end() {
                continue;
            }
            if on >= pos && on < end {
                inst.plugin.note_on(usize::try_from(on - pos).unwrap_or(0), n.pitch, n.velocity);
                if !held.contains(&n.pitch) && held.len() < 128 {
                    held.push(n.pitch);
                }
            }
            if off >= pos && off < end {
                inst.plugin.note_off(usize::try_from(off - pos).unwrap_or(0), n.pitch);
                held.retain(|p| *p != n.pitch);
            }
        }
        let near = s.tempo.samples_to_ticks(pos, sr).saturating_sub(base).saturating_sub(1)
            ..=s.tempo.samples_to_ticks(end, sr).saturating_sub(base).saturating_add(1);
        // Events before tick 0 are what a start trim hid: they don't play.
        for c in sequence.ctrls.iter().filter(|c| c.tick >= 0) {
            let tick = c.tick.saturating_add(delay).max(0);
            if !near.contains(&tick) {
                continue;
            }
            let at = s.tempo.tick_to_samples(base.saturating_add(tick), sr);
            if at >= pos && at < end && at < clip.end() {
                inst.plugin.midi(usize::try_from(at - pos).unwrap_or(0), ctrl_message(c.kind, c.value, dp));
            }
        }
    }
}

/// A controller event as a MIDI 1.0 message on channel 1 (where the notes go), with `transpose`
/// applied to a poly-pressure key.
fn ctrl_message(kind: CtrlKind, value: i32, transpose: i64) -> [u8; 3] {
    let v7 = value.clamp(0, 127) as u8;
    match kind {
        CtrlKind::Cc(n) => [0xB0, n & 0x7F, v7],
        CtrlKind::PitchBend => {
            let v = value.saturating_add(8192).clamp(0, 16383);
            [0xE0, (v & 0x7F) as u8, (v >> 7) as u8]
        }
        CtrlKind::ChannelPressure => [0xD0, v7, 0],
        CtrlKind::PolyPressure(k) => [0xA0, (i64::from(k) + transpose).clamp(0, 127) as u8, v7],
        CtrlKind::Program => [0xC0, v7, 0],
    }
}

/// Before an instrument plays from `pos`: reset its controllers, then send each one the last value
/// it had on this track before `pos`.
fn chase_controllers(s: &Session, t: &Track, pos: Samples, inst: &mut PluginSlot) {
    inst.plugin.midi(0, [0xB0, 121, 0]);
    let pos = pos.saturating_sub(midi_offset(s, t));
    const BEND: usize = 128;
    const PRESSURE: usize = 129;
    const PROGRAM: usize = 130;
    let mut last = [(i64::MIN, 0i32); 131];
    let sr = s.sample_rate;
    for clip in t.clips() {
        let ClipContent::Midi { sequence } = &clip.content else { continue };
        if clip.muted || clip.start >= pos {
            continue;
        }
        let base = s.tempo.samples_to_ticks(clip.start, sr);
        let until = pos.min(clip.end());
        for c in sequence.ctrls.iter().filter(|c| c.tick >= 0) {
            let slot = match c.kind {
                CtrlKind::Cc(n) => usize::from(n & 0x7F),
                CtrlKind::PitchBend => BEND,
                CtrlKind::ChannelPressure => PRESSURE,
                CtrlKind::Program => PROGRAM,
                CtrlKind::PolyPressure(_) => continue,
            };
            let at = s.tempo.tick_to_samples(base.saturating_add(c.tick), sr);
            if at < until
                && let Some(l) = last.get_mut(slot)
                && at >= l.0
            {
                *l = (at, c.value);
            }
        }
    }
    for (slot, &(at, value)) in last.iter().enumerate() {
        let kind = match slot {
            BEND => CtrlKind::PitchBend,
            PRESSURE => CtrlKind::ChannelPressure,
            PROGRAM => CtrlKind::Program,
            n => CtrlKind::Cc(u8::try_from(n).unwrap_or(0)),
        };
        if at != i64::MIN {
            inst.plugin.midi(0, ctrl_message(kind, value, 0));
        }
    }
}

/// Session audio shared with a sample-playing instrument.
struct PoolSample(Arc<SourceAudio>);

impl SampleSource for PoolSample {
    fn sample_rate(&self) -> f32 {
        self.0.buffer.sample_rate as f32
    }
    fn num_channels(&self) -> usize {
        self.0.buffer.num_channels()
    }
    fn channel(&self, ch: usize) -> Option<&[f32]> {
        self.0.channel(ch)
    }
}

/// Hands a strip's instrument the audio of its insert's sample source when it changed (a new
/// sample, a cleared one, or a new instance). Missing media plays nothing.
fn sync_pad_samples(strip: &mut Strip, want: Option<&soundcraft_model::Insert>, session: &Session) {
    let Some(instrument) = strip.instrument.as_mut() else { return };
    for (index, previous) in strip.pad_samples.iter_mut().enumerate() {
        let note = (36 + index) as u8;
        let audio = want.and_then(|insert| insert.pad_samples.get(&note)).and_then(|source| session.pool.get(*source));
        let same = match (previous.as_ref(), audio) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            (None, None) => true,
            _ => false,
        };
        if !same {
            let shared = audio.map(|audio| Arc::new(PoolSample(Arc::clone(audio))) as Arc<dyn SampleSource>);
            instrument.plugin.set_pad_sample(note, shared);
            *previous = audio.cloned();
        }
    }
}

fn sync_sample(strip: &mut Strip, want: Option<&soundcraft_model::Insert>, s: &Session) {
    let audio = want.and_then(|i| i.sample).and_then(|id| s.pool.get(id));
    let same = match (strip.sample.as_ref(), audio) {
        (Some(a), Some(b)) => Arc::ptr_eq(a, b),
        (None, None) => true,
        _ => false,
    };
    if same {
        return;
    }
    if let Some(inst) = strip.instrument.as_mut() {
        let shared = audio.map(|a| Arc::new(PoolSample(Arc::clone(a))) as Arc<dyn SampleSource>);
        inst.plugin.set_sample(shared);
    }
    strip.sample = audio.cloned();
}

/// Record insert latency without processing audio, so this block can compensate for it.
fn note_insert_latency(t: &Track, strip: &mut Strip, pos: Samples) {
    strip.pad_effects.prepare(t);
    let mut latency = strip.pad_effects.latency.saturating_add(instrument_latency(t, strip));
    for (i, ins) in t.mixer.inserts.iter().enumerate() {
        let (Some(ins), Some(Some(slot))) = (ins, strip.plugins.get_mut(i)) else { continue };
        if !ins.active || ins.bypass || slot.failed {
            continue;
        }
        apply_params(slot, ins, t, i, pos);
        latency = latency.saturating_add(slot.plugin.latency());
    }
    strip.latency = latency.min(MAX_LATENCY);
}

fn apply_params(slot: &mut PluginSlot, ins: &soundcraft_model::Insert, t: &Track, i: usize, pos: Samples) {
    if i == INSTRUMENT_SLOT && t.instrument_slot.is_none() { return apply_values(slot, ins, |_, value| value); }
    // Automation lanes address insert slots; the instrument (`INSTRUMENT_SLOT`) has none, so it
    // must not pick up slot A's lanes.
    let address = if i == INSTRUMENT_SLOT { t.instrument_insert_slot().unwrap_or(INSTRUMENT_SLOT) } else { i };
    let Ok(slot_u8) = u8::try_from(address) else {
        return apply_values(slot, ins, |_, v| v);
    };
    let automated = t.mixer.automation_mode.reads()
        && t.mixer.automation_mode != soundcraft_model::AutomationMode::Write
        && t.automation.iter().any(|l| l.enabled && matches!(&l.param, AutoParam::Plugin { slot, .. } if *slot == slot_u8) && !l.points.is_empty());
    apply_values(slot, ins, |k, val| {
        if automated
            && let Some(l) = t.automation.iter().find(|l| l.enabled && matches!(&l.param, AutoParam::Plugin { slot, param } if *slot == slot_u8 && param == k))
            && !l.points.is_empty()
        {
            return l.value_at(pos, val);
        }
        val
    });
    if automated {
        for lane in &t.automation {
            if lane.enabled && !lane.points.is_empty()
                && let AutoParam::Plugin { slot: address, param } = &lane.param
                && *address == slot_u8 && !ins.params.contains_key(param)
            {
                slot.plugin.set_param(param, lane.value_at(pos, 0.0));
            }
        }
    }
}

fn has_plugin_automation(track: &Track, address: usize) -> bool {
    u8::try_from(address).ok().is_some_and(|address| track.automation.iter().any(|lane| {
        lane.enabled && !lane.points.is_empty() && matches!(&lane.param, AutoParam::Plugin { slot, .. } if *slot == address)
    })) && track.mixer.automation_mode.reads() && track.mixer.automation_mode != soundcraft_model::AutomationMode::Write
}

fn sidechain_input<'a>(session: &Session, track: &Track, slot: usize, busses: &'a HashMap<BusId, BusBuf>) -> Option<(&'a [Vec<f32>], usize)> {
    let bus = busses.get(&plugin_sidechain(session, track.id, slot)?)?;
    let base = if let Route::Bus(input) = &track.mixer.input { busses.get(input).map_or(0, |bus| bus.arrival.saturating_add(bus.master_latency)) } else { 0 };
    let arrival = (0..=soundcraft_model::INSERT_SLOTS).filter_map(|slot| plugin_sidechain(session, track.id, slot)).filter_map(|id| busses.get(&id)).map(|bus| bus.arrival.saturating_add(bus.master_latency)).max().unwrap_or(0).max(base);
    Some((&bus.buf, if session.edit.delay_compensation { arrival.saturating_sub(bus.arrival.saturating_add(bus.master_latency)) } else { 0 }))
}

fn prepare_sidechain(slot: &mut PluginSlot, input: Option<(&[Vec<f32>], usize)>, frames: usize) {
    let Some((source, delay)) = input else { return };
    for (channel, destination) in slot.key_audio.iter_mut().enumerate() {
        let source = source.get(channel.min(source.len().saturating_sub(1)));
        for (frame, destination) in destination.iter_mut().take(frames).enumerate() { *destination = source.and_then(|channel| channel.get(frame)).copied().unwrap_or(0.0); }
    }
    slot.key_delay.set(delay, slot.key_audio.len());
    slot.key_delay.process(&mut slot.key_audio, frames);
}

fn process_insert(slot: &mut PluginSlot, insert: &soundcraft_model::Insert, track: &Track, address: usize,
    session: &Session, pos: Samples, transport: &Transport, audio: &mut [Vec<f32>], frames: usize, sidechain: Option<(&[Vec<f32>], usize)>)
{
    prepare_sidechain(slot, sidechain, frames);
    let automated = has_plugin_automation(track, address);
    if !automated {
        apply_params(slot, insert, track, address, pos);
        slot.plugin.set_transport(transport);
        slot.plugin.set_sidechain(if sidechain.is_some() { slot.key_audio.as_slice() } else { &[] }, 0, frames);
        slot.plugin.process(audio, frames);
        capture_outputs(slot, 0, frames);
        return;
    }
    for frame in 0..frames {
        let at = pos.saturating_add(frame as i64);
        apply_params(slot, insert, track, address, at);
        slot.plugin.set_transport(&transport_at(session, at, transport.playing, transport.recording));
        for (source, destination) in audio.iter().zip(&mut slot.sample) {
            if let Some(destination) = destination.first_mut() { *destination = source.get(frame).copied().unwrap_or(0.0); }
        }
        slot.plugin.set_sidechain(if sidechain.is_some() { slot.key_audio.as_slice() } else { &[] }, frame, 1);
        slot.plugin.process(&mut slot.sample, 1);
        capture_outputs(slot, frame, 1);
        for (source, destination) in slot.sample.iter().zip(audio.iter_mut()) {
            if let Some(destination) = destination.get_mut(frame) { *destination = source.first().copied().unwrap_or(0.0); }
        }
    }
}

/// Sends each stored param (as mapped by `value`) to the plugin when it changed since last time.
fn apply_values(slot: &mut PluginSlot, ins: &soundcraft_model::Insert, value: impl Fn(&str, f32) -> f32) {
    if ins.plugin == "drum_rack" {
        let parameters = slot.plugin.info().params;
        if slot.applied.len() != parameters.len() {
            slot.applied = vec![f32::NAN; parameters.len()];
        }
        for (parameter, last) in parameters.iter().zip(slot.applied.iter_mut()) {
            let val = value(parameter.id, ins.params.get(parameter.id).copied().unwrap_or(parameter.default));
            if val.to_bits() != last.to_bits() {
                slot.plugin.set_param(parameter.id, val);
                *last = val;
            }
        }
        return;
    }
    if slot.applied.len() != ins.params.len() {
        slot.applied = vec![f32::NAN; ins.params.len()];
    }
    for ((k, v), last) in ins.params.iter().zip(slot.applied.iter_mut()) {
        let val = value(k, *v);
        if val.to_bits() != last.to_bits() {
            slot.plugin.set_param(k, val);
            *last = val;
        }
    }
}

fn transport_at(s: &Session, pos: Samples, playing: bool, recording: bool) -> Transport {
    let sr = s.sample_rate;
    let ticks = Some(s.tempo.samples_to_ticks_f(pos, sr)).filter(|t| t.is_finite()).unwrap_or(0.0);
    let tick = ticks.floor() as i64;
    let meter = s.tempo.meter_at_tick(tick);
    let bar = s.tempo.bar_beat_at_tick(tick).bar;
    let q = TICKS_PER_QUARTER as f64;
    Transport {
        playing,
        recording,
        tempo: s.tempo.tempo_at_tick(tick),
        numerator: meter.numerator,
        denominator: meter.denominator,
        samples: pos,
        seconds: pos as f64 / sr.as_f64().max(1.0),
        quarters: ticks / q,
        bar_start: s.tempo.bar_start_tick(bar) as f64 / q,
        bar: bar - 1,
    }
}

fn instrument_latency(t: &Track, strip: &Strip) -> usize {
    match (&t.instrument, &strip.instrument) {
        (Some(model), Some(slot)) if model.active && !model.bypass && !slot.failed => slot.plugin.latency(),
        _ => 0,
    }
}

fn automation_lane<'a>(track: &'a Track, parameter: &AutoParam) -> Option<&'a soundcraft_model::AutomationLane> {
    (track.mixer.automation_mode.reads() && track.mixer.automation_mode != soundcraft_model::AutomationMode::Write)
        .then(|| track.lane(parameter))
        .flatten()
        .filter(|lane| lane.enabled && !lane.points.is_empty())
}

struct FaderAutomation<'a> {
    volume: Option<&'a soundcraft_model::AutomationLane>,
    trim: Option<&'a soundcraft_model::AutomationLane>,
    mute: Option<&'a soundcraft_model::AutomationLane>,
    vca_volume: Option<&'a soundcraft_model::AutomationLane>,
    vca_mute: Option<&'a soundcraft_model::AutomationLane>,
    base: f32,
    vca_base: f32,
    muted: bool,
}

impl<'a> FaderAutomation<'a> {
    fn new(track: &'a Track, vca: Option<&'a Track>) -> Self {
        Self {
            volume: automation_lane(track, &AutoParam::Volume),
            trim: track.automation.iter().find(|lane| {
                track.mixer.automation_mode.reads()
                    && track.mixer.automation_mode != soundcraft_model::AutomationMode::Write
                    && lane.enabled && !lane.points.is_empty()
                    && matches!(&lane.param, AutoParam::Plugin { slot: u8::MAX, param } if param == "trim")
            }),
            mute: automation_lane(track, &AutoParam::Mute),
            vca_volume: vca.and_then(|track| automation_lane(track, &AutoParam::Volume)),
            vca_mute: vca.and_then(|track| automation_lane(track, &AutoParam::Mute)),
            base: track.mixer.volume_db,
            vca_base: vca.map_or(0.0, |track| track.mixer.volume_db),
            muted: (track.mixer.mute && automation_lane(track, &AutoParam::Mute).is_none()) || vca.is_some_and(|track| track.mixer.mute && automation_lane(track, &AutoParam::Mute).is_none()),
        }
    }

    fn gain_at(&self, at: Samples) -> f32 {
        if self.muted || self.mute.is_some_and(|lane| lane.value_at(at, 0.0) >= 0.5) || self.vca_mute.is_some_and(|lane| lane.value_at(at, 0.0) >= 0.5) {
            return 0.0;
        }
        let db = self.volume.map_or(self.base, |lane| lane.value_at(at, self.base))
            + self.trim.map_or(0.0, |lane| lane.value_at(at, 0.0))
            + self.vca_volume.map_or(self.vca_base, |lane| lane.value_at(at, self.vca_base));
        db_to_gain(db.min(12.0))
    }
}

fn pan_at(t: &Track, idx: usize, pos: Samples) -> f32 {
    let base = t.mixer.pan.get(idx).copied().unwrap_or(if idx == 0 { 0.0 } else { 1.0 });
    automation_lane(t, &AutoParam::Pan(u8::try_from(idx).unwrap_or(0))).map_or(base, |lane| lane.value_at(pos, base))
}

fn pan_segment(t: &Track, pos: Samples, start: usize, frames: usize) -> (Samples, usize) {
    let automated = t.mixer.automation_mode.reads()
        && t.automation.iter().any(|lane| lane.enabled && matches!(lane.param, AutoParam::Pan(_)) && !lane.points.is_empty());
    (pos.saturating_add(start as i64), if automated { start.saturating_add(1).min(frames) } else { frames })
}

fn copy_audio(source: &[Vec<f32>], destination: &mut [Vec<f32>], frames: usize) {
    for (source, destination) in source.iter().zip(destination) {
        for (value, sample) in destination.iter_mut().zip(source).take(frames) {
            *value = *sample;
        }
    }
}

fn peak(x: &[f32]) -> f32 {
    x.iter().fold(0.0f32, |m, v| if v.is_finite() { m.max(v.abs()) } else { m })
}

/// Per-block routing gains: `m[src][dst]`.
type Matrix = [[f32; MAX_CHANNELS]; MAX_CHANNELS];

/// How a source is panned: the stereo pan pair (mono uses `[0]`) and the optional surround pan.
struct PanSpec<'a> {
    stereo: [f32; 2],
    surround: Option<&'a SurroundPan>,
}

fn identity_matrix(n: usize) -> Matrix {
    let mut m = [[0.0; MAX_CHANNELS]; MAX_CHANNELS];
    for (i, row) in m.iter_mut().enumerate().take(n) {
        if let Some(g) = row.get_mut(i) {
            *g = 1.0;
        }
    }
    m
}

/// ITU-R BS.775 stereo fold-down gains (to L, to R) for one speaker: C and surrounds at -3 dB,
/// the centre surround at -6 dB per side, LFE dropped.
pub fn itu_stereo_fold(sp: Speaker) -> (f32, f32) {
    use Speaker::*;
    let h = std::f32::consts::FRAC_1_SQRT_2;
    match sp {
        L | Lc | Lw => (1.0, 0.0),
        R | Rc | Rw => (0.0, 1.0),
        C => (h, h),
        Lfe => (0.0, 0.0),
        Cs => (0.5, 0.5),
        Ls | Lss | Lrs | Ltf | Ltm | Ltr => (h, 0.0),
        Rs | Rss | Rrs | Rtf | Rtm | Rtr => (0.0, h),
    }
}

/// Speaker directions of a format (for the DSP panner). Returns the count written.
fn layout_of(fmt: ChannelFormat, out: &mut [SpeakerPos; MAX_CHANNELS]) -> usize {
    let sp = fmt.speakers();
    for (o, s) in out.iter_mut().zip(sp.iter()) {
        *o = SpeakerPos { az: s.azimuth(), el: s.elevation(), lfe: s.is_lfe() };
    }
    sp.len().min(MAX_CHANNELS)
}

fn surround_params(sp: &SurroundPan, dx: f32) -> SurroundParams {
    SurroundParams { x: (sp.x + dx).clamp(-1.0, 1.0), y: sp.y, z: sp.z, divergence: sp.divergence, center: sp.center / 100.0 }
}

/// Routing gains from a source (`ns` channels of `src_fmt`) into a destination (`nd` channels of
/// `dst_fmt`). See the crate docs for the rules.
fn build_matrix(src_fmt: ChannelFormat, ns: usize, dst_fmt: ChannelFormat, nd: usize, pan: &PanSpec<'_>, law: PanLaw) -> Matrix {
    let mut m = [[0.0f32; MAX_CHANNELS]; MAX_CHANNELS];
    let (ns, nd) = (ns.min(MAX_CHANNELS), nd.min(MAX_CHANNELS));
    if ns == 0 || nd == 0 {
        return m;
    }
    if ns == 1 && nd == 1 {
        m[0][0] = 1.0;
        return m;
    }
    let set = |m: &mut Matrix, s: usize, d: usize, g: f32| {
        if let Some(x) = m.get_mut(s).and_then(|r| r.get_mut(d)) {
            *x += g;
        }
    };
    if nd == 1 {
        // Mono destination: the stereo routing summed at -6 dB.
        let st = build_matrix(src_fmt, ns, ChannelFormat::Stereo, 2, pan, law);
        for (row, srow) in m.iter_mut().zip(st.iter()).take(ns) {
            row[0] = 0.5 * (srow[0] + srow[1]);
        }
        return m;
    }
    let src_sp = src_fmt.speakers();
    let src_amb = src_fmt.is_ambisonic() && ns >= 4;
    if nd == 2 && !dst_fmt.is_ambisonic() {
        match ns {
            1 => {
                let (gl, gr) = gains(pan.stereo[0], law);
                m[0][0] = gl;
                m[0][1] = gr;
            }
            2 if !src_amb => {
                let (a_l, a_r) = gains(pan.stereo[0], PanLaw::Zero);
                let (b_l, b_r) = gains(pan.stereo[1], PanLaw::Zero);
                m[0] = [0.0; MAX_CHANNELS];
                m[0][0] = a_l;
                m[0][1] = a_r;
                m[1][0] = b_l;
                m[1][1] = b_r;
            }
            _ if src_amb => {
                for (d, az) in [(0usize, -30.0f32), (1, 30.0)] {
                    let g = soundcraft_dsp::pan::ambisonic_decode(az, 0.0, 2);
                    for (c, gc) in g.iter().enumerate() {
                        set(&mut m, c, d, *gc);
                    }
                }
            }
            _ if src_sp.len() == ns => {
                for (s, sp) in src_sp.iter().enumerate() {
                    let (l, r) = itu_stereo_fold(*sp);
                    set(&mut m, s, 0, l);
                    set(&mut m, s, 1, r);
                }
            }
            _ => {
                // Unknown layout: first two channels to L/R, the rest to the centre.
                let h = std::f32::consts::FRAC_1_SQRT_2;
                m[0][0] = 1.0;
                m[1][1] = 1.0;
                for row in m.iter_mut().take(ns).skip(2) {
                    row[0] = h;
                    row[1] = h;
                }
            }
        }
        return m;
    }
    if ns > 2 && src_fmt == dst_fmt && ns == nd {
        return identity_matrix(ns);
    }
    // Multichannel destination.
    let mut layout = [SpeakerPos::default(); MAX_CHANNELS];
    let nl = layout_of(dst_fmt, &mut layout);
    let layout = layout.get(..nl).unwrap_or(&[]);
    let dst_sp = dst_fmt.speakers();
    let dst_amb = dst_fmt.is_ambisonic();
    let find = |sp: Speaker| dst_sp.iter().position(|x| *x == sp).filter(|i| *i < nd);
    let mut g = [0.0f32; MAX_CHANNELS];
    if dst_amb {
        if src_amb || (src_fmt.is_ambisonic() && ns > 2) {
            return identity_matrix(ns.min(nd));
        }
        let mut enc = |m: &mut Matrix, s: usize, az: f32, el: f32, spread: f32| {
            soundcraft_dsp::pan::ambisonic_encode(az, el, spread, &mut g);
            for (d, gd) in g.iter().enumerate().take(nd) {
                set(m, s, d, *gd);
            }
        };
        match (ns, pan.surround) {
            (1 | 2, Some(sp)) => {
                for s in 0..ns {
                    let dx = if ns == 2 { if s == 0 { -1.0 } else { 1.0 } } else { 0.0 };
                    let p = surround_params(sp, dx);
                    enc(&mut m, s, soundcraft_dsp::pan::puck_azimuth(&[], p.x, p.y), p.z * 90.0, p.divergence);
                }
            }
            (1, None) => enc(&mut m, 0, pan.stereo[0].clamp(-1.0, 1.0) * 30.0, 0.0, 0.0),
            (2, None) => {
                enc(&mut m, 0, -30.0, 0.0, 0.0);
                enc(&mut m, 1, 30.0, 0.0, 0.0);
            }
            _ => {
                for (s, sp) in src_sp.iter().enumerate().take(ns) {
                    if !sp.is_lfe() {
                        enc(&mut m, s, sp.azimuth(), sp.elevation(), 0.0);
                    }
                }
            }
        }
        return m;
    }
    if dst_sp.len() != nd {
        // No layout to pan on: channel for channel.
        return identity_matrix(ns.min(nd));
    }
    let (li, ri) = (find(Speaker::L), find(Speaker::R));
    match (ns, pan.surround) {
        (1 | 2, Some(sp)) if !src_amb => {
            for s in 0..ns {
                let dx = if ns == 2 { if s == 0 { -1.0 } else { 1.0 } } else { 0.0 };
                soundcraft_dsp::pan::surround_gains(layout, &surround_params(sp, dx), &mut g);
                for (d, gd) in g.iter().enumerate().take(nd) {
                    set(&mut m, s, d, *gd);
                }
                if let Some(lfe) = find(Speaker::Lfe)
                    && sp.lfe_db > -143.9
                {
                    set(&mut m, s, lfe, db_to_gain(sp.lfe_db.min(12.0)) / ns as f32);
                }
            }
        }
        (1, None) => {
            let (gl, gr) = gains(pan.stereo[0], law);
            if let (Some(l), Some(r)) = (li, ri) {
                set(&mut m, 0, l, gl);
                set(&mut m, 0, r, gr);
            }
        }
        (2, None) if !src_amb => {
            let (a_l, a_r) = gains(pan.stereo[0], PanLaw::Zero);
            let (b_l, b_r) = gains(pan.stereo[1], PanLaw::Zero);
            if let (Some(l), Some(r)) = (li, ri) {
                set(&mut m, 0, l, a_l);
                set(&mut m, 0, r, a_r);
                set(&mut m, 1, l, b_l);
                set(&mut m, 1, r, b_r);
            }
        }
        _ if src_amb => {
            let n_spk = dst_sp.iter().filter(|s| !s.is_lfe()).count();
            for (d, sp) in dst_sp.iter().enumerate().take(nd) {
                if sp.is_lfe() {
                    continue;
                }
                let dec = soundcraft_dsp::pan::ambisonic_decode(sp.azimuth(), sp.elevation(), n_spk);
                for (c, gc) in dec.iter().enumerate() {
                    set(&mut m, c, d, *gc);
                }
            }
        }
        _ if src_sp.len() == ns => {
            for (s, sp) in src_sp.iter().enumerate() {
                if let Some(d) = find(*sp) {
                    set(&mut m, s, d, 1.0);
                } else if sp.is_lfe() {
                    // No LFE in the destination: dropped.
                } else {
                    soundcraft_dsp::pan::direction_gains(layout, sp.azimuth(), sp.elevation(), &mut g);
                    for (d, gd) in g.iter().enumerate().take(nd) {
                        set(&mut m, s, d, *gd);
                    }
                }
            }
        }
        _ => return identity_matrix(ns.min(nd)),
    }
    m
}

/// `dst[d] += Σ_s src[s] × gain × m[s][d]` for every destination channel (no allocation).
fn apply_matrix(src: &[Vec<f32>], frames: usize, dst: &mut [Vec<f32>], m: &Matrix, gain: f32) {
    apply_matrix_span(src, 0..frames, dst, m, gain);
}

/// [`apply_matrix`] over the frames in `span` only.
fn apply_matrix_span(src: &[Vec<f32>], span: std::ops::Range<usize>, dst: &mut [Vec<f32>], m: &Matrix, gain: f32) {
    let ns = src.len().min(MAX_CHANNELS);
    for (d, out) in dst.iter_mut().enumerate().take(MAX_CHANNELS) {
        let mut idx = [(0usize, 0.0f32); MAX_CHANNELS];
        let mut k = 0;
        for (s, row) in m.iter().enumerate().take(ns) {
            let g = row.get(d).copied().unwrap_or(0.0);
            if g != 0.0
                && let Some(slot) = idx.get_mut(k)
            {
                *slot = (s, g);
                k += 1;
            }
        }
        let taps = idx.get(..k).unwrap_or(&[]);
        if taps.is_empty() {
            continue;
        }
        for (i, o) in out.iter_mut().enumerate().take(span.end).skip(span.start) {
            let mut acc = 0.0f32;
            for &(s, g) in taps {
                acc += src.get(s).and_then(|c| c.get(i)).copied().unwrap_or(0.0) * gain * g;
            }
            *o += acc;
        }
    }
}

/// Ceiling on one in-memory offline render (samples summed over channels): 2^29 f32 = 2 GiB, about
/// 93 minutes of stereo at 48 kHz. Longer requests are truncated rather than exhausting memory;
/// [`RangeRender`] streams any length.
pub const MAX_RENDER_SAMPLES: usize = 1 << 29;

/// Offline render of the main mix over `range` (planar, [`main_channels`] channels in SMPTE/WAV
/// order). The mix's delay-compensation latency is removed, so the result lines up with the
/// timeline.
pub fn render_range(s: &Session, range: Range, block: usize) -> Vec<Vec<f32>> {
    render_in_memory(s, None, range, block)
}

/// Offline render of one bus over `range` (planar, the bus format's channel count).
/// The compensation delay written onto the bus is removed (track inserts, and the aux returns
/// when an aux returns onto it), so the bus lines up with the timeline. An unknown bus is silent.
pub fn render_bus(s: &Session, bus: BusId, range: Range, block: usize) -> Vec<Vec<f32>> {
    render_in_memory(s, Some(bus), range, block)
}

fn render_in_memory(s: &Session, bus: Option<BusId>, range: Range, block: usize) -> Vec<Vec<f32>> {
    let nch = source_channels(s, bus);
    let len = usize::try_from(range.len().max(0)).unwrap_or(0).min(MAX_RENDER_SAMPLES / nch.max(1));
    let mut out: Vec<Vec<f32>> = (0..nch).map(|_| Vec::with_capacity(len)).collect();
    let mut render = RangeRender::new(s, bus, Range::new(range.start, range.start + len as i64), block);
    while let Some((chunk, n)) = render.next_block(s) {
        for (o, c) in out.iter_mut().zip(chunk) {
            o.extend_from_slice(c.get(..n).unwrap_or_default());
        }
    }
    out
}

/// Channels of the main mix, or of `bus` (none for an unknown bus).
pub fn source_channels(s: &Session, bus: Option<BusId>) -> usize {
    match bus {
        Some(id) => s.bus(id).map_or(0, |b| b.format.channels()),
        None => main_channels(s),
    }
}

/// [`render_range`] or [`render_bus`] of any length, a block at a time.
pub struct RangeRender {
    eng: MixEngine,
    bus: Option<BusId>,
    tmp: Vec<Vec<f32>>,
    start: Samples,
    done: usize,
    total: usize,
    latency: usize,
}

impl RangeRender {
    /// Renders the main mix over `range`, or `bus` when one is named.
    pub fn new(s: &Session, bus: Option<BusId>, range: Range, block: usize) -> Self {
        let nch = source_channels(s, bus);
        let eng = MixEngine::new(s.sample_rate.as_f64() as f32, block);
        let tmp = vec![vec![0.0f32; eng.max_block()]; nch];
        let len = if nch == 0 { 0 } else { usize::try_from(range.len().max(0)).unwrap_or(0) };
        RangeRender { eng, bus, tmp, start: range.start, done: 0, total: len, latency: 0 }
    }

    fn render(&mut self, s: &Session, pos: Samples, n: usize) {
        match self.bus {
            Some(id) => {
                self.eng.render(s, pos, n, &mut []);
                self.eng.copy_bus(id, n, &mut self.tmp);
            }
            None => self.eng.render(s, pos, n, &mut self.tmp),
        }
    }

    /// Renders one more block of the mix of `s` (the session given to [`RangeRender::new`]) and
    /// returns it as `(channels, n)`: the next `n` samples of the range lead each channel (none
    /// while the mix's latency is still being skipped). `None` once the range is done.
    pub fn next_block(&mut self, s: &Session) -> Option<(&[Vec<f32>], usize)> {
        if self.done >= self.total {
            return None;
        }
        let n = (self.total - self.done).min(self.eng.max_block());
        self.render(s, self.start + self.done as i64, n);
        if self.done == 0 {
            // The first block tells the mix's latency: render that much more and drop the head.
            self.latency = match self.bus {
                Some(b) => self.eng.bus_latency(b),
                None => self.eng.latency,
            };
            self.total = self.total.saturating_add(self.latency);
        }
        let skip = self.latency.saturating_sub(self.done).min(n);
        self.done += n;
        if skip > 0 && skip < n {
            for c in &mut self.tmp {
                c.copy_within(skip..n, 0);
            }
        }
        Some((&self.tmp, n - skip))
    }
}

/// ITU-R BS.775 stereo fold-down of planar audio in `fmt` (C and surrounds at -3 dB, LFE dropped;
/// Ambisonics play their W channel). Mono/stereo input is returned unchanged.
pub fn fold_down_stereo(fmt: ChannelFormat, ch: &[Vec<f32>]) -> Vec<Vec<f32>> {
    if ch.len() <= 2 {
        return ch.to_vec();
    }
    let len = ch.iter().map(Vec::len).max().unwrap_or(0);
    let mut out = vec![vec![0.0f32; len]; 2];
    let sp = fmt.speakers();
    let h = std::f32::consts::FRAC_1_SQRT_2;
    for (c, src) in ch.iter().enumerate() {
        let (gl, gr) = match sp.get(c) {
            Some(x) if sp.len() == ch.len() => itu_stereo_fold(*x),
            _ if c == 0 => (h, h),
            _ => (0.0, 0.0),
        };
        for (g, dst) in [(gl, 0usize), (gr, 1)] {
            if g == 0.0 {
                continue;
            }
            if let Some(d) = out.get_mut(dst) {
                for (o, x) in d.iter_mut().zip(src.iter()) {
                    *o += x * g;
                }
            }
        }
    }
    out
}

/// Render only one track's clips (no mixer processing) — Consolidate.
pub fn render_clips(s: &Session, track: TrackId, range: Range) -> Vec<Vec<f32>> {
    let Some(t) = s.track(track) else { return Vec::new() };
    let len = usize::try_from(range.len().max(0)).unwrap_or(0).min(MAX_RENDER_SAMPLES / t.channels().max(1));
    let mut out = vec![vec![0.0f32; len]; t.channels().max(1)];
    let mut scratch = Vec::new();
    for c in t.clips().iter().filter(|c| !c.muted && c.range().overlaps(&range)) {
        match clip_fx_params(s, c.id.0) {
            None => render_clip(s, c, range.start, len, &mut out, &mut scratch),
            Some(params) => {
                let mut tmp = vec![vec![0.0f32; len]; out.len()];
                render_clip(s, c, range.start, len, &mut tmp, &mut scratch);
                let mut fx = ClipFx::new(s.sample_rate.as_f64() as f32, tmp.len());
                fx.configure(params);
                let mut done = 0;
                while done < len {
                    let n = (len - done).min(4096);
                    let mut block: Vec<Vec<f32>> = tmp.iter().map(|ch| ch.get(done..done + n).map(<[f32]>::to_vec).unwrap_or_default()).collect();
                    fx.process(&mut block, n);
                    for (o, b) in out.iter_mut().zip(block.iter()) {
                        if let Some(dst) = o.get_mut(done..done + n) {
                            for (x, y) in dst.iter_mut().zip(b.iter()) {
                                *x += *y;
                            }
                        }
                    }
                    done += n;
                }
            }
        }
    }
    out
}

/// Render one track through its inserts (pre-fader) — Commit / Freeze.
pub fn render_track_pre_fader(s: &Session, track: TrackId, range: Range) -> Vec<Vec<f32>> {
    let mut solo = s.clone();
    // Multichannel tracks render into a main mix of their own format (straight through).
    let fmt = s.track(track).map_or(ChannelFormat::Stereo, |t| if t.channels() > 2 { t.format } else { ChannelFormat::Stereo });
    solo.outputs = vec![soundcraft_model::OutputPath { name: "Out".into(), first_channel: 0, format: fmt }];
    for t in &mut solo.tracks {
        if t.id == track {
            t.mixer.volume_db = 0.0;
            t.mixer.mute = false;
            t.mixer.solo = false;
            t.mixer.output = Route::Main;
            t.mixer.pan = match t.channels() {
                1 => vec![0.0],
                _ => vec![-1.0, 1.0],
            };
            t.automation.retain(|l| matches!(l.param, AutoParam::Plugin { .. }));
            t.mixer.sends.iter_mut().for_each(|x| *x = None);
            t.mixer.surround = None;
        } else {
            t.inactive = true;
        }
    }
    let mut out = render_range(&solo, range, 1024);
    // Mono tracks: fold back to one channel (undo the centre pan law).
    if s.track(track).is_some_and(|t| t.channels() == 1)
        && let Some(l) = out.first().cloned()
    {
        let g = std::f32::consts::SQRT_2;
        out = vec![l.iter().map(|x| x * g).collect()];
    }
    out
}

/// A built-in plugin, else a hosted CLAP plugin (`clap:<id>`).
fn create_plugin(id: &str) -> Option<Box<dyn Plugin>> {
    soundcraft_dsp::create(id)
        .or_else(|| soundcraft_clap_host::create(id))
        .or_else(|| soundcraft_vst3_host::create(id))
        .or_else(|| soundcraft_au_host::create(id))
}

#[cfg(test)]
mod audio_thread_tests {
    use super::*;

    #[test]
    fn delay_updates_preserve_a_steady_signal_and_the_prepared_storage() {
        let mut delay = DelayLine::default();
        delay.reserve(256, 1);
        delay.set(2, 1);
        let storage = delay.bufs[0].as_ptr();
        let mut audio = vec![vec![0.25; 256]];
        delay.process(&mut audio, 256);
        delay.set(32, 1);
        audio[0].fill(0.25);
        delay.process(&mut audio, 256);
        assert_eq!(audio[0], vec![0.25; 256]);
        assert_eq!(storage, delay.bufs[0].as_ptr());
        delay.set(0, 1);
        audio[0].fill(0.25);
        delay.process(&mut audio, 256);
        assert_eq!(audio[0], vec![0.25; 256]);
    }

    #[test]
    fn marked_rendering_never_hands_strips_to_the_general_worker_pool() {
        std::thread::spawn(|| {
            mark_audio_thread();
            let owner = std::thread::current().id();
            let mut work = [0; 8];
            run_strips(&mut work, |value| {
                assert_eq!(std::thread::current().id(), owner);
                *value = 1;
            });
            assert_eq!(work, [1; 8]);
        }).join().unwrap();
    }

    #[test]
    fn only_a_marked_thread_is_the_audio_thread() {
        assert!(!on_audio_thread());
        let marked = std::thread::spawn(|| {
            let before = on_audio_thread();
            mark_audio_thread();
            (before, on_audio_thread())
        })
        .join()
        .unwrap();
        assert_eq!(marked, (false, true));
        assert!(!on_audio_thread(), "marking another thread leaves this one alone");
    }

    /// What `on_audio_thread` says inside each strip job, for strips run from a thread that is
    /// (or is not) the audio thread.
    fn seen_by_strips(audio: bool) -> Vec<bool> {
        std::thread::spawn(move || {
            if audio {
                mark_audio_thread();
            }
            let mut work = vec![None; 64];
            run_strips(&mut work, |w| {
                // Long enough that the pool's workers take part.
                std::thread::sleep(std::time::Duration::from_millis(1));
                *w = Some(on_audio_thread());
            });
            work.into_iter().map(|w| w.unwrap()).collect()
        })
        .join()
        .unwrap()
    }

    #[test]
    fn strips_rendered_for_the_audio_thread_count_as_the_audio_thread_and_only_then() {
        assert!(seen_by_strips(true).iter().all(|&rt| rt), "a worker rendering for the audio thread is on it");
        assert!(seen_by_strips(false).iter().all(|&rt| !rt), "the workers don't stay marked afterwards");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use soundcraft_audio_io::AudioBuffer;
    use soundcraft_model::{Insert, SourceAudio, SourceId};
    use std::sync::Arc;

    fn synth_session(level_db: f32) -> Session {
        use soundcraft_midi::{Note, Sequence};
        let mut s = Session::default();
        let t = s.add_track(TrackKind::Instrument, ChannelFormat::Stereo, None);
        let mut seq = Sequence::default();
        seq.notes.push(Note { pitch: 60, velocity: 100, release_velocity: 64, channel: 0, start: 0, length: 960 });
        let cid = s.new_clip_id();
        let tr = s.track_mut(t).unwrap();
        tr.playlist_mut().unwrap().clips.push(Clip::midi(cid, "n", 0, 24_000, seq));
        let mut ins = Insert::new("subtractive_synth");
        ins.params.insert("level".into(), level_db);
        tr.instrument = Some(ins);
        s
    }

    #[test]
    fn displayed_instrument_order_controls_the_audio_chain() {
        let mut session = synth_session(-6.0);
        let reference = render_range(&session, Range::new(0, 12_000), 512);
        let mut gain = Insert::new("gain");
        gain.params.insert("gain".into(), -12.0);
        session.tracks[0].mixer.inserts[0] = Some(gain.clone());
        session.tracks[0].instrument_slot = Some(1);
        assert_eq!(render_range(&session, Range::new(0, 12_000), 512), reference);
        session.tracks[0].mixer.inserts[0] = None;
        session.tracks[0].mixer.inserts[1] = Some(gain);
        session.tracks[0].instrument_slot = Some(0);
        let after = render_range(&session, Range::new(0, 12_000), 512);
        let energy = |audio: &[Vec<f32>]| audio[0][6_000..].iter().map(|sample| sample * sample).sum::<f32>();
        let ratio = energy(&after) / energy(&reference);
        assert!((ratio - soundcraft_dsp::db_to_gain(-24.0)).abs() < 0.01);
    }

    #[test]
    fn stored_instrument_params_reach_the_plugin() {
        // #152: a saved instrument level of -12 dB must render quieter than -6 dB.
        // RMS over the held part of the note, past any parameter smoothing.
        let rms = |db: f32| {
            let out = render_range(&synth_session(db), Range::new(0, 12_000), 512);
            let tail = out[0].get(6_000..).unwrap_or_default();
            (tail.iter().map(|x| x * x).sum::<f32>() / tail.len().max(1) as f32).sqrt()
        };
        let (loud, quiet) = (rms(-6.0), rms(-12.0));
        assert!(loud > 0.0, "the synth should sound");
        assert!((quiet / loud - 0.5).abs() < 0.05, "-12 dB vs -6 dB should halve the level: {quiet} / {loud}");
    }

    #[test]
    fn insert_slot_a_automation_does_not_drive_the_instrument() {
        let mut s = synth_session(-6.0);
        let reference = render_range(&s, Range::new(0, 12_000), 512);
        let tr = &mut s.tracks[0];
        let mut lane = soundcraft_model::AutomationLane::new(AutoParam::Plugin { slot: 0, param: "level".into() });
        lane.set_point(0, -48.0);
        tr.automation.push(lane);
        assert_eq!(render_range(&s, Range::new(0, 12_000), 512), reference);
    }

    #[test]
    fn unrelated_interface_values_do_not_rebuild_audio_graph() {
        let mut session = Session::default();
        let original = structure_fingerprint(&session);
        session.edit.values.insert("view.test_scroll".into(), 123.0);
        assert_eq!(structure_fingerprint(&session), original);
        session.edit.values.insert("clip_fx.1.gain".into(), -3.0);
        assert_ne!(structure_fingerprint(&session), original);
        let effects = structure_fingerprint(&session);
        session.edit.flags.insert("clip_fx.bypass.1".into());
        assert_ne!(structure_fingerprint(&session), effects);
    }

    fn session_with_dc(level: f32, frames: usize) -> (Session, TrackId) {
        let mut s = Session::default();
        let t = add_dc_track(&mut s, level, frames);
        (s, t)
    }

    fn add_dc_track(s: &mut Session, level: f32, frames: usize) -> TrackId {
        let t = s.add_track(TrackKind::Audio, ChannelFormat::Mono, None);
        let buf = AudioBuffer { sample_rate: 48_000, channels: vec![vec![level; frames]] };
        s.pool.insert(SourceId(900), Arc::new(SourceAudio::new(buf)));
        let id = s.new_clip_id();
        if let Some(pl) = s.track_mut(t).and_then(|t| t.playlist_mut()) {
            pl.clips.push(Clip::audio(id, "dc", SourceId(900), 0, 0, frames as i64));
        }
        t
    }

    #[test]
    fn named_hardware_outputs_reach_only_their_device_channels() {
        let (mut session, track) = session_with_dc(0.5, 128);
        session.outputs.push(soundcraft_model::OutputPath { name: "Cue".into(), first_channel: 2, format: ChannelFormat::Stereo });
        session.track_mut(track).unwrap().mixer.output = Route::Hardware("Cue".into());
        let mut mix = MixEngine::new(48_000.0, 128);
        let mut output = vec![vec![0.0; 128]; 4];
        mix.render_device(&session, 0, 128, &mut output);
        assert!(output[..2].iter().flatten().all(|sample| *sample == 0.0));
        for channel in &output[2..] { assert!((channel[64] - 0.5 * std::f32::consts::FRAC_1_SQRT_2).abs() < 1e-6); }
    }

    #[test]
    fn mute_lane_can_unmute_a_statically_muted_track() {
        let (mut session, track) = session_with_dc(0.5, 128);
        let track = session.track_mut(track).unwrap();
        track.mixer.mute = true;
        let mut lane = soundcraft_model::AutomationLane::new(AutoParam::Mute);
        lane.set_point(0, 0.0);
        track.automation.push(lane);
        let output = render_range(&session, Range::new(0, 128), 128);
        assert!(output[0][64] > 0.3);
    }

    #[test]
    fn mono_center_pan_is_minus_3db() {
        let (s, _) = session_with_dc(0.5, 4800);
        let out = render_range(&s, Range::new(0, 4800), 512);
        let expect = 0.5 * std::f32::consts::FRAC_1_SQRT_2;
        assert!((out[0][1000] - expect).abs() < 1e-3, "{}", out[0][1000]);
        assert!((out[1][1000] - expect).abs() < 1e-3);
    }

    #[test]
    fn fader_mute_and_solo() {
        let (mut s, t) = session_with_dc(0.5, 4800);
        s.track_mut(t).unwrap().mixer.volume_db = -6.0;
        let out = render_range(&s, Range::new(0, 4800), 512);
        let expect = 0.5 * std::f32::consts::FRAC_1_SQRT_2 * db_to_gain(-6.0);
        assert!((out[0][2000] - expect).abs() < 1e-3);
        s.track_mut(t).unwrap().mixer.mute = true;
        let out = render_range(&s, Range::new(0, 4800), 512);
        assert!(out[0][2000].abs() < 1e-6);
        // Soloing another track mutes this one.
        s.track_mut(t).unwrap().mixer.mute = false;
        let other = s.add_track(TrackKind::Audio, ChannelFormat::Mono, None);
        s.track_mut(other).unwrap().mixer.solo = true;
        let out = render_range(&s, Range::new(0, 4800), 512);
        assert!(out[0][2000].abs() < 1e-6);
    }

    #[test]
    fn hard_pans() {
        let (mut s, t) = session_with_dc(0.5, 4800);
        s.track_mut(t).unwrap().mixer.pan = vec![-1.0];
        let out = render_range(&s, Range::new(0, 4800), 256);
        assert!(out[0][100] > 0.49 && out[1][100].abs() < 1e-4);
    }

    #[test]
    fn fade_curvature_reaches_the_rendered_audio() {
        for fade_in in [true, false] {
            for curvature in [-0.5, 0.0, 0.5] {
                let (mut s, t) = session_with_dc(1.0, 8192);
                s.track_mut(t).unwrap().mixer.pan = vec![-1.0];
                let fade = soundcraft_model::Fade { len: 8192, shape: soundcraft_model::FadeShape::SCurve, curvature };
                let c = &mut s.track_mut(t).unwrap().playlist_mut().unwrap().clips[0];
                if fade_in {
                    c.fade_in = fade;
                } else {
                    c.fade_out = fade;
                }
                let out = render_range(&s, Range::new(0, 8192), 512);
                let expected = if curvature < 0.0 {
                    0.2
                } else if curvature > 0.0 {
                    0.8
                } else {
                    0.5
                };
                assert!((out[0][4096] - expected).abs() < 1e-5, "{fade_in}, {curvature}: {} vs {expected}", out[0][4096]);
                assert!(out[1][4096].abs() < 1e-6);
                assert!(out[0][if fade_in { 0 } else { 8191 }].abs() < 1e-4);
            }
        }
    }

    #[test]
    fn pan_automation_does_not_depend_on_the_block_size() {
        // Bounces render in 1024-frame blocks, playback in whatever its callback asks for (#244).
        let (mut s, t) = session_with_dc(0.5, 4800);
        {
            let l = s.track_mut(t).unwrap().lane_mut(&AutoParam::Pan(0));
            l.set_point(0, -1.0);
            l.set_point(480, 1.0);
        }
        let bounce = render_range(&s, Range::new(0, 4800), 1024);
        assert!(bounce[0][600].abs() < 1e-4 && bounce[1][600] > 0.49, "{} {}", bounce[0][600], bounce[1][600]);
        for block in [512, 100, 37] {
            assert_eq!(render_range(&s, Range::new(0, 4800), block), bounce, "block {block}");
        }
    }

    #[test]
    fn fades_and_clip_gain_apply() {
        let (mut s, t) = session_with_dc(1.0, 48_000);
        {
            let c = &mut s.track_mut(t).unwrap().playlist_mut().unwrap().clips[0];
            c.fade_in = soundcraft_model::Fade { len: 1000, shape: soundcraft_model::FadeShape::Linear, curvature: 0.0 };
            c.gain_db = -6.0;
        }
        let out = render_range(&s, Range::new(0, 2000), 512);
        let g = std::f32::consts::FRAC_1_SQRT_2 * db_to_gain(-6.0);
        assert!(out[0][0].abs() < 1e-3);
        assert!((out[0][500] - 0.5 * g).abs() < 0.02, "{}", out[0][500]);
        assert!((out[0][1500] - g).abs() < 1e-3);
    }

    #[test]
    fn sends_feed_aux_via_bus() {
        let (mut s, t) = session_with_dc(0.5, 4800);
        let bus = s.add_bus("Verb", ChannelFormat::Stereo);
        let aux = s.add_track(TrackKind::Aux, ChannelFormat::Stereo, Some("Verb"));
        s.track_mut(aux).unwrap().mixer.input = Route::Bus(bus);
        {
            let tr = s.track_mut(t).unwrap();
            tr.mixer.output = Route::None;
            let mut snd = soundcraft_model::SendSlot::new(Route::Bus(bus));
            snd.level_db = 0.0;
            tr.mixer.sends[0] = Some(snd);
        }
        let out = render_range(&s, Range::new(0, 4800), 512);
        assert!(out[0][1000] > 0.1, "aux should carry the send: {}", out[0][1000]);
    }

    #[test]
    fn render_bus_is_the_bus_not_the_main_mix() {
        let (mut s, t) = session_with_dc(0.5, 4800);
        let stem = s.add_bus("Stem", ChannelFormat::Stereo);
        let empty = s.add_bus("Empty", ChannelFormat::Stereo);
        s.track_mut(t).unwrap().mixer.output = Route::Bus(stem);
        let main = render_range(&s, Range::new(0, 4800), 512);
        let bus = render_bus(&s, stem, Range::new(0, 4800), 512);
        let silent = render_bus(&s, empty, Range::new(0, 4800), 512);
        assert!(main[0][1000].abs() < 1e-4, "main should not carry a track routed to the bus: {}", main[0][1000]);
        assert!(bus[0][1000].abs() > 0.1, "bus should carry the track: {}", bus[0][1000]);
        assert!(silent.iter().all(|c| c.iter().all(|x| x.abs() < 1e-6)));
    }

    #[test]
    fn volume_automation_ramps() {
        let (mut s, t) = session_with_dc(0.5, 48_000);
        {
            let tr = s.track_mut(t).unwrap();
            let l = tr.lane_mut(&AutoParam::Volume);
            l.set_point(0, 0.0);
            l.set_point(24_000, -144.0);
        }
        let out = render_range(&s, Range::new(0, 48_000), 512);
        assert!(out[0][100] > 0.3);
        assert!(out[0][30_000].abs() < 1e-4);
    }

    #[test]
    fn inserts_process_and_survive_unknown_plugins() {
        let (mut s, t) = session_with_dc(0.5, 4800);
        s.track_mut(t).unwrap().mixer.inserts[0] = Some(Insert::new("does-not-exist"));
        let out = render_range(&s, Range::new(0, 4800), 512);
        assert!(out[0][100] > 0.3);
        let id = soundcraft_dsp::plugins().iter().find(|p| p.id.contains("gain")).map(|p| p.id).unwrap_or("gain");
        let mut ins = Insert::new(id);
        ins.params.insert("gain".into(), -6.0);
        s.track_mut(t).unwrap().mixer.inserts[0] = Some(ins);
        let _ = render_range(&s, Range::new(0, 4800), 512);
    }

    /// A built-in gain behind a third-party id, with a log of parameter sets.
    struct Stateful {
        inner: Box<dyn Plugin>,
        blob: Vec<u8>,
        sets: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl Plugin for Stateful {
        fn info(&self) -> &'static soundcraft_dsp::PluginInfo {
            self.inner.info()
        }
        fn prepare(&mut self, sr: f32, mb: usize, ch: usize) {
            self.inner.prepare(sr, mb, ch);
        }
        fn reset(&mut self) {
            self.inner.reset();
        }
        fn set_param(&mut self, id: &str, v: f32) -> bool {
            self.sets.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            self.inner.set_param(id, v)
        }
        fn param(&self, id: &str) -> Option<f32> {
            self.inner.param(id)
        }
        fn process(&mut self, io: &mut [Vec<f32>], frames: usize) {
            self.inner.process(io, frames);
        }
        fn state_reader(&mut self) -> Option<Box<dyn soundcraft_dsp::PluginStateReader>> {
            let blob = self.blob.clone();
            Some(Box::new(move || Some(blob.clone())))
        }
    }

    struct Clock {
        inner: Box<dyn Plugin>,
        seen: Arc<std::sync::Mutex<Vec<Transport>>>,
    }

    impl Plugin for Clock {
        fn info(&self) -> &'static soundcraft_dsp::PluginInfo {
            self.inner.info()
        }
        fn prepare(&mut self, sr: f32, mb: usize, ch: usize) {
            self.inner.prepare(sr, mb, ch);
        }
        fn reset(&mut self) {
            self.inner.reset();
        }
        fn set_param(&mut self, id: &str, v: f32) -> bool {
            self.inner.set_param(id, v)
        }
        fn param(&self, id: &str) -> Option<f32> {
            self.inner.param(id)
        }
        fn process(&mut self, io: &mut [Vec<f32>], frames: usize) {
            self.inner.process(io, frames);
        }
        fn set_transport(&mut self, t: &Transport) {
            self.seen.lock().unwrap().push(*t);
        }
    }

    #[test]
    fn plugins_get_the_session_transport() {
        let (mut s, t) = session_with_dc(0.5, 48_000 * 4);
        s.tempo.set_tempo(0, 90.0).unwrap();
        s.tempo.set_meter(0, 3, 4).unwrap();
        s.track_mut(t).unwrap().mixer.inserts[0] = Some(Insert::new("clap:test.clock"));
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let clock = Clock { inner: soundcraft_dsp::create("gain").unwrap(), seen: Arc::clone(&seen) };
        let mut eng = MixEngine::new(48_000.0, 512);
        eng.set_external_instances(true);
        eng.adopt(vec![PreparedInstance { track: t, slot: 0, id: "clap:test.clock".into(), ch: 1, plugin: Box::new(clock) }]);
        render_block(&mut eng, &s, 96_000);
        eng.monitor_only = true;
        render_block(&mut eng, &s, 96_000);
        let seen = seen.lock().unwrap();
        let t0 = seen[0];
        assert!(t0.playing && !t0.recording);
        assert_eq!((t0.tempo, t0.numerator, t0.denominator, t0.samples, t0.bar), (90.0, 3, 4, 96_000, 1));
        assert!((t0.seconds - 2.0).abs() < 1e-9 && (t0.quarters - 3.0).abs() < 1e-9 && (t0.bar_start - 3.0).abs() < 1e-9);
        assert!(!seen[1].playing);
    }

    struct Ears {
        inner: Box<dyn Plugin>,
        heard: Arc<std::sync::Mutex<Vec<(usize, [u8; 3])>>>,
    }

    impl Plugin for Ears {
        fn info(&self) -> &'static soundcraft_dsp::PluginInfo {
            self.inner.info()
        }
        fn prepare(&mut self, sr: f32, mb: usize, ch: usize) {
            self.inner.prepare(sr, mb, ch);
        }
        fn reset(&mut self) {
            self.inner.reset();
        }
        fn set_param(&mut self, id: &str, v: f32) -> bool {
            self.inner.set_param(id, v)
        }
        fn param(&self, id: &str) -> Option<f32> {
            self.inner.param(id)
        }
        fn process(&mut self, io: &mut [Vec<f32>], frames: usize) {
            self.inner.process(io, frames);
        }
        fn midi(&mut self, offset: usize, msg: [u8; 3]) {
            self.heard.lock().unwrap().push((offset, msg));
        }
    }

    #[test]
    fn controllers_play_at_their_offsets_and_are_chased_after_a_seek() {
        let mut s = Session::default();
        let t = s.add_track(TrackKind::Instrument, ChannelFormat::Stereo, None);
        s.track_mut(t).unwrap().instrument = Some(Insert::new("clap:test.ears"));
        let cc = |tick, kind, value| soundcraft_midi::CtrlEvent { tick, channel: 0, kind, value };
        let ctrls = vec![cc(4, CtrlKind::Cc(64), 127), cc(960, CtrlKind::PitchBend, -8192), cc(1920, CtrlKind::Cc(64), 0)];
        let seq = soundcraft_midi::Sequence { ctrls, ..Default::default() };
        let cid = s.new_clip_id();
        s.track_mut(t).unwrap().playlist_mut().unwrap().clips.push(Clip::midi(cid, "m", 0, 48_000 * 4, seq));
        let heard = Arc::new(std::sync::Mutex::new(Vec::new()));
        let ears = Ears { inner: soundcraft_dsp::create("gain").unwrap(), heard: Arc::clone(&heard) };
        let mut eng = MixEngine::new(48_000.0, 512);
        eng.set_external_instances(true);
        eng.adopt(vec![PreparedInstance { track: t, slot: INSTRUMENT_SLOT, id: "clap:test.ears".into(), ch: 2, plugin: Box::new(ears) }]);
        render_block(&mut eng, &s, 0);
        assert_eq!(std::mem::take(&mut *heard.lock().unwrap()), vec![(0, [0xB0, 121, 0]), (100, [0xB0, 64, 127])]);
        render_block(&mut eng, &s, 36_000);
        assert_eq!(std::mem::take(&mut *heard.lock().unwrap()), vec![(0, [0xB0, 121, 0]), (0, [0xB0, 64, 127]), (0, [0xE0, 0, 0])]);
        render_block(&mut eng, &s, 36_512);
        assert!(heard.lock().unwrap().is_empty());
    }

    struct Keys {
        inner: Box<dyn Plugin>,
        heard: Arc<std::sync::Mutex<Vec<(u8, u8)>>>,
    }

    impl Plugin for Keys {
        fn info(&self) -> &'static soundcraft_dsp::PluginInfo {
            self.inner.info()
        }
        fn prepare(&mut self, sr: f32, mb: usize, ch: usize) {
            self.inner.prepare(sr, mb, ch);
        }
        fn reset(&mut self) {
            self.inner.reset();
        }
        fn set_param(&mut self, id: &str, v: f32) -> bool {
            self.inner.set_param(id, v)
        }
        fn param(&self, id: &str) -> Option<f32> {
            self.inner.param(id)
        }
        fn process(&mut self, io: &mut [Vec<f32>], frames: usize) {
            self.inner.process(io, frames);
        }
        fn note_on(&mut self, _offset: usize, note: u8, velocity: u8) {
            self.heard.lock().unwrap().push((note, velocity));
        }
    }

    #[test]
    fn real_time_properties_reach_the_instrument() {
        let mut s = Session::default();
        let t = s.add_track(TrackKind::Instrument, ChannelFormat::Stereo, None);
        s.track_mut(t).unwrap().instrument = Some(Insert::new("clap:test.keys"));
        let mut seq = soundcraft_midi::Sequence::default();
        seq.notes.push(soundcraft_midi::Note { pitch: 60, velocity: 100, release_velocity: 64, channel: 0, start: 0, length: 480 });
        let cid = s.new_clip_id();
        s.track_mut(t).unwrap().playlist_mut().unwrap().clips.push(Clip::midi(cid, "m", 0, 48_000, seq));
        s.edit.values.insert(format!("rtp.{}.transpose", t.0), 12.0);
        s.edit.values.insert(format!("rtp.{}.velocity", t.0), -20.0);
        let heard = Arc::new(std::sync::Mutex::new(Vec::new()));
        let keys = Keys { inner: soundcraft_dsp::create("gain").unwrap(), heard: Arc::clone(&heard) };
        let mut eng = MixEngine::new(48_000.0, 512);
        eng.set_external_instances(true);
        eng.adopt(vec![PreparedInstance { track: t, slot: INSTRUMENT_SLOT, id: "clap:test.keys".into(), ch: 2, plugin: Box::new(keys) }]);
        render_block(&mut eng, &s, 0);
        assert_eq!(*heard.lock().unwrap(), vec![(72, 80)]);
    }

    fn render_block(eng: &mut MixEngine, s: &Session, pos: i64) -> f32 {
        let mut out = vec![vec![0.0f32; 512]; 2];
        eng.render(s, pos, 512, &mut out);
        out[0][500]
    }

    #[test]
    fn external_instances_are_adopted_and_retired() {
        let (mut s, t) = session_with_dc(0.5, 48_000);
        let mut ins = Insert::new("clap:test.fake");
        ins.params.insert("gain".into(), -6.0);
        s.track_mut(t).unwrap().mixer.inserts[0] = Some(ins);
        let specs = instance_specs(&s);
        assert_eq!(specs, vec![InstanceSpec { track: t, slot: 0, id: "clap:test.fake".into(), ch: 1, state: None }]);
        let mut eng = MixEngine::new(48_000.0, 512);
        eng.set_external_instances(true);
        // Nothing to adopt yet: the slot passes audio through (and sync never tried to load a
        // CLAP plugin on this thread).
        let dry = render_block(&mut eng, &s, 0);
        assert!(dry > 0.3, "{dry}");
        let sets = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut gain = soundcraft_dsp::create("gain").unwrap();
        gain.prepare(48_000.0, 512, 1);
        let fake = Stateful { inner: gain, blob: Vec::new(), sets: Arc::clone(&sets) };
        // An instance for the wrong channel count is retired, not used.
        let wrong = Stateful { inner: soundcraft_dsp::create("gain").unwrap(), blob: Vec::new(), sets: Arc::clone(&sets) };
        eng.adopt(vec![PreparedInstance { track: t, slot: 0, id: "clap:test.fake".into(), ch: 2, plugin: Box::new(wrong) }]);
        assert!(render_block(&mut eng, &s, 512) > 0.3);
        assert_eq!(eng.take_retired().len(), 1);
        eng.adopt(vec![PreparedInstance { track: t, slot: 0, id: "clap:test.fake".into(), ch: 1, plugin: Box::new(fake) }]);
        let mut wet = 0.0;
        for b in 2..20 {
            wet = render_block(&mut eng, &s, b * 512);
        }
        assert!((wet / dry - 0.501).abs() < 0.01, "{wet} vs {dry}");
        assert!(sets.load(std::sync::atomic::Ordering::Relaxed) > 0, "no stored state: session params are pushed");
        assert!(eng.take_retired().is_empty());
        // Removing the insert retires the instance instead of dropping it here.
        s.track_mut(t).unwrap().mixer.inserts[0] = None;
        render_block(&mut eng, &s, 20 * 512);
        assert_eq!(eng.take_retired().len(), 1);
        // Instances nobody claims are retired too; drain_plugins empties the engine.
        eng.adopt(vec![PreparedInstance { track: t, slot: 3, id: "clap:x".into(), ch: 1, plugin: soundcraft_dsp::create("gain").unwrap() }]);
        render_block(&mut eng, &s, 21 * 512);
        assert_eq!(eng.take_retired().len(), 1);
        assert!(eng.drain_plugins().is_empty());
    }

    struct Nan(Box<dyn Plugin>);

    impl Plugin for Nan {
        fn info(&self) -> &'static soundcraft_dsp::PluginInfo {
            self.0.info()
        }
        fn prepare(&mut self, sr: f32, mb: usize, ch: usize) {
            self.0.prepare(sr, mb, ch);
        }
        fn reset(&mut self) {
            self.0.reset();
        }
        fn set_param(&mut self, id: &str, v: f32) -> bool {
            self.0.set_param(id, v)
        }
        fn param(&self, id: &str) -> Option<f32> {
            self.0.param(id)
        }
        fn process(&mut self, io: &mut [Vec<f32>], frames: usize) {
            io.iter_mut().for_each(|c| c.iter_mut().take(frames).for_each(|x| *x = f32::NAN));
        }
    }

    fn nan(track: TrackId, slot: usize, ch: usize) -> Vec<PreparedInstance> {
        vec![PreparedInstance { track, slot, id: "clap:test.nan".into(), ch, plugin: Box::new(Nan(soundcraft_dsp::create("gain").unwrap())) }]
    }

    #[test]
    fn an_insert_that_puts_out_nan_is_taken_out_until_the_next_reset() {
        let (mut s, a) = session_with_dc(0.5, 48_000);
        let b = add_dc_track(&mut s, 0.5, 48_000);
        s.track_mut(a).unwrap().mixer.inserts[2] = Some(Insert::new("clap:test.nan"));
        let mut eng = MixEngine::new(48_000.0, 512);
        eng.set_external_instances(true);
        let both = render_block(&mut eng, &s, 0);
        eng.adopt(nan(a, 2, 1));
        let only_b = render_block(&mut eng, &s, 512);
        assert!(only_b > 0.3 && (only_b - both / 2.0).abs() < 1e-6, "{only_b} vs {both}");
        assert_eq!(eng.meters[&a].plugin_failures, PluginFailures { count: 1, last: 2 });
        assert_eq!(eng.meters[&b].plugin_failures, PluginFailures::default());
        assert_eq!(render_block(&mut eng, &s, 1024), both);
        eng.reset();
        assert_eq!(render_block(&mut eng, &s, 1536), only_b);
        assert_eq!(eng.meters[&a].plugin_failures.count, 2);
    }

    #[test]
    fn nan_from_an_instrument_or_a_master_insert_is_contained() {
        let mut s = synth_session(-6.0);
        let synth = s.tracks[0].id;
        s.track_mut(synth).unwrap().instrument = Some(Insert::new("clap:test.nan"));
        let b = add_dc_track(&mut s, 0.5, 48_000);
        let mut eng = MixEngine::new(48_000.0, 512);
        eng.set_external_instances(true);
        eng.adopt(nan(synth, INSTRUMENT_SLOT, 2));
        let only_b = render_block(&mut eng, &s, 0);
        assert!(only_b > 0.3, "{only_b}");
        assert_eq!(eng.meters[&synth].plugin_failures, PluginFailures { count: 1, last: INSTRUMENT_SLOT });
        assert_eq!(eng.meters[&b].plugin_failures, PluginFailures::default());
        let m = s.add_track(TrackKind::Master, ChannelFormat::Stereo, None);
        s.track_mut(m).unwrap().mixer.inserts[0] = Some(Insert::new("clap:test.nan"));
        eng.adopt(nan(m, 0, 2));
        assert_eq!(render_block(&mut eng, &s, 512), 0.0);
        assert_eq!(eng.meters[&m].plugin_failures, PluginFailures { count: 1, last: 0 });
        assert_eq!(render_block(&mut eng, &s, 1024), only_b);
    }

    #[test]
    fn a_new_instance_replaces_a_matching_one_in_its_slot() {
        // The host removed and re-added the plugin, and both session updates reached the audio
        // thread in one go: the slot still holds the old instance (same id, same channels), but
        // the host made a new one and drives its editor. The new one must win, or the editor
        // talks to an instance that was retired ("the plugin is gone").
        let (mut s, t) = session_with_dc(0.5, 48_000);
        s.track_mut(t).unwrap().mixer.inserts[0] = Some(Insert::new("clap:test.fake"));
        let mut eng = MixEngine::new(48_000.0, 512);
        eng.set_external_instances(true);
        let sets = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let make = |blob: &[u8]| {
            let mut gain = soundcraft_dsp::create("gain").unwrap();
            gain.prepare(48_000.0, 512, 1);
            Box::new(Stateful { inner: gain, blob: blob.to_vec(), sets: Arc::clone(&sets) })
        };
        eng.adopt(vec![PreparedInstance { track: t, slot: 0, id: "clap:test.fake".into(), ch: 1, plugin: make(b"old") }]);
        render_block(&mut eng, &s, 0);
        assert!(eng.take_retired().is_empty());
        eng.adopt(vec![PreparedInstance { track: t, slot: 0, id: "clap:test.fake".into(), ch: 1, plugin: make(b"new") }]);
        render_block(&mut eng, &s, 512);
        let mut retired = eng.take_retired();
        assert_eq!(retired.len(), 1, "the old instance is retired");
        assert_eq!(retired[0].save_state(), Some(b"old".to_vec()), "the new instance stays");
    }

    #[test]
    fn stored_state_comes_first_then_session_params() {
        let (mut s, t) = session_with_dc(0.5, 48_000);
        let mut ins = Insert::new("vst3:00000000000000000000000000000001");
        ins.params.insert("gain".into(), -6.0);
        ins.set_state_bytes(b"stored");
        s.track_mut(t).unwrap().mixer.inserts[0] = Some(ins);
        assert_eq!(instance_specs(&s)[0].state.as_deref(), Some(&b"stored"[..]));
        let mut eng = MixEngine::new(48_000.0, 512);
        eng.set_external_instances(true);
        let sets = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let fake = Stateful { inner: soundcraft_dsp::create("gain").unwrap(), blob: Vec::new(), sets: Arc::clone(&sets) };
        eng.adopt(vec![PreparedInstance { track: t, slot: 0, id: "vst3:00000000000000000000000000000001".into(), ch: 1, plugin: Box::new(fake) }]);
        render_block(&mut eng, &s, 0);
        assert_eq!(sets.load(std::sync::atomic::Ordering::Relaxed), 1, "session params apply once");
        render_block(&mut eng, &s, 512);
        assert_eq!(sets.load(std::sync::atomic::Ordering::Relaxed), 1);
        s.track_mut(t).unwrap().mixer.inserts[0].as_mut().unwrap().params.insert("gain".into(), -12.0);
        render_block(&mut eng, &s, 1024);
        assert_eq!(sets.load(std::sync::atomic::Ordering::Relaxed), 2, "later session edits apply");
        // Offline (not external): unknown third-party plugins are simply absent.
        let out = render_range(&s, Range::new(0, 1024), 512);
        assert!(out[0][100] > 0.3);
    }

    #[test]
    fn clip_effects_gain_and_trim_automation_apply() {
        let (mut s, t) = session_with_dc(0.5, 4800);
        let cid = s.track(t).unwrap().clips()[0].id.0;
        s.edit.values.insert(format!("clip_fx.{cid}.gain"), -6.0);
        let out = render_range(&s, Range::new(0, 4800), 512);
        let expect = 0.5 * std::f32::consts::FRAC_1_SQRT_2 * db_to_gain(-6.0);
        assert!((out[0][2000] - expect).abs() < 0.01, "{}", out[0][2000]);
        s.edit.set_flag(&format!("clip_fx.bypass.{cid}"), true);
        let out = render_range(&s, Range::new(0, 4800), 512);
        assert!((out[0][2000] - 0.5 * std::f32::consts::FRAC_1_SQRT_2).abs() < 0.01);
        s.track_mut(t).unwrap().lane_mut(&AutoParam::Plugin { slot: u8::MAX, param: "trim".into() }).set_point(0, -12.0);
        let out = render_range(&s, Range::new(0, 4800), 512);
        assert!(out[0][2000] < 0.2, "{}", out[0][2000]);
    }

    #[test]
    fn delay_compensation_aligns_latent_tracks() {
        let mut s = Session::default();
        let mut imp = vec![0.0f32; 48_000];
        imp[1000] = 1.0;
        s.pool.insert(SourceId(900), Arc::new(SourceAudio::new(AudioBuffer { sample_rate: 48_000, channels: vec![imp] })));
        let mut ids = Vec::new();
        for (pan, fx) in [(-1.0f32, true), (1.0, false)] {
            let t = s.add_track(TrackKind::Audio, ChannelFormat::Mono, None);
            let cid = s.new_clip_id();
            let tr = s.track_mut(t).unwrap();
            tr.playlist_mut().unwrap().clips.push(Clip::audio(cid, "i", SourceId(900), 0, 0, 48_000));
            tr.mixer.pan = vec![pan];
            if fx {
                tr.mixer.inserts[0] = Some(Insert::new("maximizer"));
            }
            ids.push(t);
        }
        let argmax = |c: &[f32]| c.iter().enumerate().max_by(|a, b| a.1.abs().total_cmp(&b.1.abs())).map(|(i, _)| i).unwrap();
        let lat = soundcraft_dsp::create("maximizer").unwrap().latency();
        assert!(lat > 0, "test needs a latent plugin");
        let out = render_range(&s, Range::new(0, 8000), 512);
        assert_eq!(argmax(&out[0]), argmax(&out[1]), "PDC should align L and R");
        s.edit.delay_compensation = false;
        let out = render_range(&s, Range::new(0, 8000), 512);
        assert_ne!(argmax(&out[0]), argmax(&out[1]));
    }

    /// A reset (stop, locate) must not leave the previous position's audio in the alignment delay.
    #[test]
    fn reset_clears_delay_compensation_history() {
        let (mut s, t) = session_with_dc(0.5, 4800);
        s.edit.click = false;
        s.track_mut(t).unwrap().mixer.pan = vec![1.0];
        let latent = s.add_track(TrackKind::Audio, ChannelFormat::Mono, None);
        let mut comp = Insert::new("compressor");
        comp.params.insert("lookahead".into(), 5.0);
        s.track_mut(latent).unwrap().mixer.inserts[0] = Some(comp);
        let mut eng = MixEngine::new(48_000.0, 512);
        let mut out = vec![vec![0.0f32; 512]; 2];
        for b in 0..9 {
            eng.render(&s, b * 512, 512, &mut out);
        }
        assert!(eng.latency > 0 && out[1][500] > 0.3, "the fixture plays through the alignment delay");
        eng.reset();
        eng.render(&s, 1_000_000, 512, &mut out);
        assert!(out.iter().flatten().all(|x| *x == 0.0), "old aligned audio after a reset");
    }

    fn impulse_at(ch: &[f32]) -> Vec<usize> {
        ch.iter().enumerate().filter(|(_, v)| v.abs() > 1e-4).map(|(i, _)| i).collect()
    }

    /// An aux insert's lookahead is part of the mix latency on the first block, not the block after.
    #[test]
    fn delay_compensation_aligns_an_aux_insert() {
        let mut s = Session::default();
        let n = 8192;
        let mut left = vec![0.0f32; n];
        for at in [0usize, 2048, 8000] {
            left[at] = 0.25;
        }
        s.pool.insert(SourceId(901), Arc::new(SourceAudio::new(AudioBuffer { sample_rate: 48_000, channels: vec![left.clone(), left] })));
        let bus = s.add_bus("Test Bus", ChannelFormat::Stereo);
        let source = s.add_track(TrackKind::Audio, ChannelFormat::Stereo, Some("Source"));
        let aux = s.add_track(TrackKind::Aux, ChannelFormat::Stereo, Some("Return"));
        let cid = s.new_clip_id();
        s.track_mut(source).unwrap().playlist_mut().unwrap().clips.push(Clip::audio(cid, "impulses", SourceId(901), 0, 0, n as i64));
        s.track_mut(source).unwrap().mixer.output = Route::Bus(bus);
        s.track_mut(aux).unwrap().mixer.input = Route::Bus(bus);
        let render = |s: &Session, start: i64, end: i64| render_range(s, Range::new(start, end), 1024);
        let control = render(&s, 0, n as i64);
        assert_eq!(impulse_at(&control[0]), vec![0, 2048, 8000]);
        assert_eq!(impulse_at(&control[1]), impulse_at(&control[0]));

        let mut comp = Insert::new("compressor");
        comp.params.insert("lookahead".into(), 5.0);
        comp.params.insert("ratio".into(), 1.0);
        s.track_mut(source).unwrap().mixer.inserts[0] = Some(comp.clone());
        let on_source = render(&s, 0, n as i64);
        assert_eq!(impulse_at(&on_source[0]), impulse_at(&control[0]));

        s.track_mut(source).unwrap().mixer.inserts[0] = None;
        s.track_mut(aux).unwrap().mixer.inserts[0] = Some(comp);
        let on_aux = render(&s, 0, n as i64);
        assert_eq!(impulse_at(&on_aux[0]), vec![0, 2048, 8000], "aux lookahead must stay inside the bounce");
        assert_eq!(impulse_at(&on_aux[1]), impulse_at(&on_aux[0]));
        assert!((on_aux[0][8000] - 0.25).abs() < 1e-3, "{}", on_aux[0][8000]);
        let partial = render(&s, 2048, 3072);
        assert_eq!(impulse_at(&partial[0]), vec![0]);

        s.track_mut(aux).unwrap().mixer.inserts[0].as_mut().unwrap().params.insert("lookahead".into(), 0.0);
        let zero = render(&s, 0, n as i64);
        assert_eq!(impulse_at(&zero[0]), impulse_at(&control[0]));
    }

    #[test]
    fn offline_renders_line_up_with_the_timeline_in_any_block_size() {
        let mut s = Session::default();
        let mut imp = vec![0.0f32; 48_000];
        imp[1000] = 1.0;
        s.pool.insert(SourceId(900), Arc::new(SourceAudio::new(AudioBuffer { sample_rate: 48_000, channels: vec![imp] })));
        let t = s.add_track(TrackKind::Audio, ChannelFormat::Mono, None);
        let bus = s.add_bus("Stem", ChannelFormat::Stereo);
        let cid = s.new_clip_id();
        let tr = s.track_mut(t).unwrap();
        tr.playlist_mut().unwrap().clips.push(Clip::audio(cid, "i", SourceId(900), 0, 0, 48_000));
        tr.mixer.inserts[0] = Some(Insert::new("maximizer"));
        let mut send = soundcraft_model::SendSlot::new(Route::Bus(bus));
        send.level_db = 0.0;
        tr.mixer.sends[0] = Some(send);
        let latency = soundcraft_dsp::create("maximizer").unwrap().latency();
        assert!(latency > 16);
        for source in [None, Some(bus)] {
            for block in [16, 100, 512] {
                let mut got = Vec::new();
                let mut skipped = 0;
                let mut render = RangeRender::new(&s, source, Range::new(900, 2900), block);
                while let Some((chunk, n)) = render.next_block(&s) {
                    assert!(n <= block);
                    skipped += usize::from(n == 0);
                    got.extend_from_slice(&chunk[0][..n]);
                }
                assert_eq!(got.len(), 2000, "{source:?} block {block}");
                assert_eq!(skipped, latency / block, "{source:?} block {block}");
                let peak = got.iter().enumerate().max_by(|a, b| a.1.abs().total_cmp(&b.1.abs())).map(|(i, _)| i);
                assert_eq!(peak, Some(100), "{source:?} block {block}");
            }
        }
    }

    #[test]
    fn a_plugins_bogus_latency_is_capped() {
        struct Latent(Box<dyn Plugin>);
        impl Plugin for Latent {
            fn info(&self) -> &'static soundcraft_dsp::PluginInfo {
                self.0.info()
            }
            fn prepare(&mut self, sr: f32, mb: usize, ch: usize) {
                self.0.prepare(sr, mb, ch);
            }
            fn reset(&mut self) {
                self.0.reset();
            }
            fn set_param(&mut self, id: &str, v: f32) -> bool {
                self.0.set_param(id, v)
            }
            fn param(&self, id: &str) -> Option<f32> {
                self.0.param(id)
            }
            fn process(&mut self, io: &mut [Vec<f32>], frames: usize) {
                self.0.process(io, frames);
            }
            fn latency(&self) -> usize {
                u32::MAX as usize
            }
        }
        let (mut s, t) = session_with_dc(0.5, 48_000);
        let aux = s.add_track(TrackKind::Aux, ChannelFormat::Mono, None);
        let bus = s.add_bus("Serial latency", ChannelFormat::Mono);
        s.track_mut(t).unwrap().mixer.output = Route::Bus(bus);
        s.track_mut(aux).unwrap().mixer.input = Route::Bus(bus);
        let mut eng = MixEngine::new(48_000.0, 512);
        eng.set_external_instances(true);
        for track in [t, aux] {
            s.track_mut(track).unwrap().mixer.inserts[0] = Some(Insert::new("clap:test.latent"));
            let mut gain = soundcraft_dsp::create("gain").unwrap();
            gain.prepare(48_000.0, 512, 1);
            eng.adopt(vec![PreparedInstance { track, slot: 0, id: "clap:test.latent".into(), ch: 1, plugin: Box::new(Latent(gain)) }]);
        }
        render_block(&mut eng, &s, 0);
        assert_eq!((eng.track_latency, eng.latency), (MAX_LATENCY, 2 * MAX_LATENCY));
    }

    #[test]
    fn input_monitoring_replaces_clips() {
        let (mut s, t) = session_with_dc(0.5, 4800);
        let mut eng = MixEngine::new(48_000.0, 512);
        eng.input = vec![vec![0.25; 512]];
        let mut out = vec![vec![0.0; 512]; 2];
        // Not monitored: the clip plays.
        eng.render(&s, 0, 512, &mut out);
        assert!((out[0][100] - 0.5 * std::f32::consts::FRAC_1_SQRT_2).abs() < 1e-3);
        // Monitored: the input replaces it, and it still sounds when stopped.
        s.track_mut(t).unwrap().mixer.input_monitor = true;
        eng.render(&s, 512, 512, &mut out);
        assert!((out[0][100] - 0.25 * std::f32::consts::FRAC_1_SQRT_2).abs() < 1e-3, "{}", out[0][100]);
        eng.monitor_only = true;
        eng.render(&s, 1024, 512, &mut out);
        assert!(out[0][100] > 0.1);
        s.track_mut(t).unwrap().mixer.input_monitor = false;
        eng.render(&s, 1024, 512, &mut out);
        assert!(out[0][100].abs() < 1e-6, "stopped, unmonitored: silence");
    }

    #[test]
    fn armed_track_requires_explicit_input_monitoring() {
        let (mut s, t) = session_with_dc(0.5, 4800);
        s.track_mut(t).unwrap().mixer.record_arm = true;
        let mut eng = MixEngine::new(48_000.0, 512);
        eng.input = vec![vec![0.25; 512]];
        eng.monitor_only = true;
        let mut out = vec![vec![0.0; 512]; 2];
        eng.render(&s, 0, 512, &mut out);
        assert!(out.iter().all(|channel| channel.iter().all(|sample| sample.abs() < 1e-6)));
        s.track_mut(t).unwrap().mixer.input_monitor = true;
        eng.render(&s, 0, 512, &mut out);
        assert!(out[0][100].abs() > 0.1);
    }

    #[test]
    fn monitoring_never_substitutes_a_different_hardware_input() {
        let (mut s, t) = session_with_dc(0.5, 4800);
        s.track_mut(t).unwrap().mixer.input_monitor = true;
        let mut eng = MixEngine::new(48_000.0, 512);
        eng.input = vec![vec![0.25; 512]];
        eng.monitor_only = true;
        let mut out = vec![vec![0.0; 512]; 2];
        for route in [Route::None, Route::Main, Route::Bus(BusId(1)), Route::Hardware("In 2".into()), Route::Hardware("In 0".into())] {
            s.track_mut(t).unwrap().mixer.input = route;
            eng.render(&s, 0, 512, &mut out);
            assert!(out.iter().flatten().all(|sample| sample.abs() < 1e-6));
        }
    }

    #[test]
    fn empty_session_is_silent() {
        let s = Session::default();
        let out = render_range(&s, Range::new(0, 1000), 128);
        assert!(out.iter().all(|c| c.iter().all(|x| *x == 0.0)));
    }

    #[test]
    fn strip_workspace_keeps_its_allocation_between_blocks() {
        let mut s = Session::default();
        for _ in 0..6 {
            s.add_track(TrackKind::Audio, ChannelFormat::Mono, None);
        }
        let mut eng = MixEngine::new(48_000.0, 512);
        let mut out = vec![vec![0.0; 512]; 2];
        eng.render(&s, 0, 512, &mut out);
        let capacity = eng.work.capacity();
        assert!(capacity >= 6);
        eng.render(&s, 512, 512, &mut out);
        assert_eq!(eng.work.capacity(), capacity);
    }

    #[test]
    fn stopped_monitoring_does_not_click() {
        let mut s = Session::default();
        s.edit.click = true;
        let mut eng = MixEngine::new(48_000.0, 512);
        eng.metronome = true;
        eng.monitor_only = true;
        let mut out = vec![vec![0.0f32; 512]; 2];
        for _ in 0..4 {
            eng.render(&s, 0, 512, &mut out);
            assert!(out.iter().all(|c| c.iter().all(|x| *x == 0.0)));
        }
    }

    /// Renders `len` frames from zero the way playback does (metronome on), in blocks of `block`.
    fn render_playback(s: &Session, len: usize, block: usize, recording: bool) -> Vec<Vec<f32>> {
        let mut eng = MixEngine::new(s.sample_rate.as_f64() as f32, block);
        eng.metronome = true;
        eng.recording = recording;
        let mut out = vec![vec![0.0f32; len]; 2];
        let mut tmp = vec![vec![0.0f32; block]; 2];
        let mut done = 0usize;
        while done < len {
            let n = (len - done).min(block);
            eng.render(s, done as i64, n, &mut tmp);
            for (o, t) in out.iter_mut().zip(tmp.iter()) {
                if let (Some(d), Some(src)) = (o.get_mut(done..done + n), t.get(..n)) {
                    d.copy_from_slice(src);
                }
            }
            done += n;
        }
        out
    }

    #[test]
    fn click_sounds_on_every_beat_only_in_playback() {
        let mut s = Session::default();
        let beat = s.sample_rate.as_f64() as usize * 60 / 120; // 120 BPM quarter notes
        let len = beat * 8;
        s.edit.click = true;
        // Offline renders (bounces, stems) never print the metronome.
        let offline = render_range(&s, Range::new(0, len as i64), 512);
        assert!(offline.iter().all(|c| c.iter().all(|x| *x == 0.0)));

        let out = render_playback(&s, len, 512, false);
        for b in 0..8usize {
            let at = b * beat;
            let on: f32 = out[0][at..at + 200].iter().map(|x| x.abs()).fold(0.0, f32::max);
            let off: f32 = out[0][at + beat / 2..at + beat / 2 + 200].iter().map(|x| x.abs()).fold(0.0, f32::max);
            assert!(on > 0.1, "beat {b} should click, peak {on}");
            assert_eq!(off, 0.0, "between beats must stay silent");
            assert_eq!(out[0][at], out[1][at], "both channels get the click");
        }
        // Blocks that start mid-beat render the same clicks as a single pass.
        let split = render_playback(&s, len, 97, false);
        assert_eq!(out, split);
    }

    #[test]
    fn click_only_during_record_follows_recording() {
        let mut s = Session::default();
        s.edit.click = true;
        s.edit.set_flag("click.only_during_record", true);
        let idle = render_playback(&s, 48_000, 512, false);
        assert!(idle.iter().all(|c| c.iter().all(|x| *x == 0.0)));
        let rec = render_playback(&s, 48_000, 512, true);
        assert!(rec.iter().any(|c| c.iter().any(|x| x.abs() > 0.1)));
    }

    /// A session with one track of `fmt` playing a distinct DC level per channel (0.1, 0.2, …).
    fn multichannel_session(fmt: ChannelFormat, main: ChannelFormat, frames: usize) -> (Session, TrackId) {
        let mut s = Session::default();
        s.outputs[0].format = main;
        let t = s.add_track(TrackKind::Audio, fmt, None);
        let chans: Vec<Vec<f32>> = (0..fmt.channels()).map(|c| (0..frames).map(|i| 0.1 * (c + 1) as f32 + (i % 7) as f32 * 1e-3).collect()).collect();
        s.pool.insert(SourceId(901), Arc::new(SourceAudio::new(AudioBuffer { sample_rate: 48_000, channels: chans })));
        let id = s.new_clip_id();
        s.track_mut(t).unwrap().playlist_mut().unwrap().clips.push(Clip::audio(id, "mc", SourceId(901), 0, 0, frames as i64));
        (s, t)
    }

    #[test]
    fn surround_track_passes_through_bit_exact() {
        let (s, _) = multichannel_session(ChannelFormat::Surround51, ChannelFormat::Surround51, 4800);
        let src = s.pool.get(SourceId(901)).unwrap().buffer.channels.clone();
        let out = render_range(&s, Range::new(0, 4800), 512);
        assert_eq!(out.len(), 6);
        for (o, x) in out.iter().zip(src.iter()) {
            assert_eq!(o, x, "5.1 → 5.1 must be bit-exact");
        }
    }

    #[test]
    fn surround_to_stereo_folds_down_itu() {
        let (s, _) = multichannel_session(ChannelFormat::Surround51, ChannelFormat::Stereo, 4800);
        let out = render_range(&s, Range::new(0, 4800), 512);
        assert_eq!(out.len(), 2);
        let h = std::f32::consts::FRAC_1_SQRT_2;
        let x = |c: usize| 0.1 * (c + 1) as f32 + (1000 % 7) as f32 * 1e-3;
        // L R C LFE Ls Rs.
        let l = x(0) + h * x(2) + h * x(4);
        let r = x(1) + h * x(2) + h * x(5);
        assert!((out[0][1000] - l).abs() < 1e-5, "{} vs {l}", out[0][1000]);
        assert!((out[1][1000] - r).abs() < 1e-5, "{} vs {r}", out[1][1000]);
    }

    #[test]
    fn mono_track_on_surround_main_pans() {
        let (mut s, t) = session_with_dc(0.5, 4800);
        s.outputs[0].format = ChannelFormat::Surround51;
        // No surround pan: stereo behaviour on L/R.
        let out = render_range(&s, Range::new(0, 4800), 512);
        assert_eq!(out.len(), 6);
        let h = 0.5 * gains(0.0, PanLaw::Minus3).0;
        assert!((out[0][100] - h).abs() < 1e-6 && (out[1][100] - h).abs() < 1e-6);
        assert!(out[2..].iter().all(|c| c[100].abs() < 1e-7));
        // Front centre: the centre speaker only.
        s.track_mut(t).unwrap().mixer.surround = Some(SurroundPan::default());
        let out = render_range(&s, Range::new(0, 4800), 512);
        assert!((out[2][100] - 0.5).abs() < 1e-4, "{}", out[2][100]);
        assert!(out.iter().enumerate().all(|(c, x)| c == 2 || x[100].abs() < 1e-4));
        // Rear right with LFE: Rs plus the LFE send.
        s.track_mut(t).unwrap().mixer.surround = Some(SurroundPan { x: 1.0, y: -1.0, lfe_db: -6.0, ..SurroundPan::default() });
        let mut eng = MixEngine::new(48_000.0, 512);
        let mut buf = vec![vec![0.0; 512]; 6];
        eng.render(&s, 0, 512, &mut buf);
        assert!((buf[5][100] - 0.5).abs() < 1e-4 && (buf[3][100] - 0.5 * db_to_gain(-6.0)).abs() < 1e-4);
        assert_eq!(eng.main_meter.peaks.len(), 6);
        assert_eq!(eng.meters.get(&t).map(|m| m.peaks.len()), Some(1));
        // A stereo device buffer gets the first two channels.
        let mut two = vec![vec![1.0; 512]; 2];
        eng.render(&s, 512, 512, &mut two);
        assert!(two[0][10].abs() < 1e-6);
    }

    #[test]
    fn surround_busses_and_master_fader() {
        let (mut s, t) = multichannel_session(ChannelFormat::Surround51, ChannelFormat::Surround51, 4800);
        let bus = s.add_bus("Stem", ChannelFormat::Surround51);
        let aux = s.add_track(TrackKind::Aux, ChannelFormat::Surround51, Some("Stem"));
        s.track_mut(aux).unwrap().mixer.input = Route::Bus(bus);
        s.track_mut(t).unwrap().mixer.output = Route::Bus(bus);
        let m = s.add_track(TrackKind::Master, ChannelFormat::Surround51, None);
        s.track_mut(m).unwrap().mixer.volume_db = -6.0;
        let out = render_range(&s, Range::new(0, 4800), 512);
        let g = db_to_gain(-6.0);
        for (c, ch) in out.iter().enumerate() {
            let x = 0.1 * (c + 1) as f32 + (1000 % 7) as f32 * 1e-3;
            assert!((ch[1000] - x * g).abs() < 1e-5, "channel {c}: {} vs {}", ch[1000], x * g);
        }
        let (mut s, t) = session_with_dc(0.5, 4800);
        let bus = s.add_bus("Mono", ChannelFormat::Mono);
        let aux = s.add_track(TrackKind::Aux, ChannelFormat::Mono, Some("M"));
        s.track_mut(aux).unwrap().mixer.input = Route::Bus(bus);
        s.track_mut(aux).unwrap().mixer.pan = vec![-1.0];
        s.track_mut(t).unwrap().mixer.output = Route::Bus(bus);
        let out = render_range(&s, Range::new(0, 4800), 512);
        assert!((out[0][1000] - 0.5).abs() < 1e-6, "{}", out[0][1000]);
        assert!(out[1][1000].abs() < 1e-6);
    }

    #[test]
    fn surround_upmix_and_downmix_between_layouts() {
        // 5.1 → 7.1: shared speakers map 1:1; 5.x surrounds pan between the 7.1 sides and rears.
        let (s, _) = multichannel_session(ChannelFormat::Surround51, ChannelFormat::Surround71, 2000);
        let out = render_range(&s, Range::new(0, 2000), 512);
        assert_eq!(out.len(), 8);
        let x = |c: usize| 0.1 * (c + 1) as f32 + (100 % 7) as f32 * 1e-3;
        for (c, ch) in out.iter().enumerate().take(4) {
            assert!((ch[100] - x(c)).abs() < 1e-6);
        }
        let e_ls = out[4][100].powi(2) + out[6][100].powi(2);
        assert!((e_ls - x(4).powi(2)).abs() < 1e-5, "Ls energy is preserved");
    }
}

#[cfg(test)]
mod drum_audition_tests {
    use super::*;

    fn session() -> (Session, TrackId, TrackId) {
        let mut session = Session::default();
        let source = soundcraft_model::SourceId(700);
        session.pool.insert(source, Arc::new(SourceAudio::new(soundcraft_audio_io::AudioBuffer {
            sample_rate: 48_000, channels: vec![vec![0.5; 48_000]],
        })));
        let first = session.add_track(TrackKind::Instrument, ChannelFormat::Stereo, Some("Rack A"));
        let second = session.add_track(TrackKind::Instrument, ChannelFormat::Stereo, Some("Rack B"));
        for id in [first, second] {
            let mut instrument = soundcraft_model::Insert::new("drum_rack");
            instrument.pad_samples.insert(36, source);
            session.track_mut(id).unwrap().instrument = Some(instrument);
        }
        (session, first, second)
    }

    fn peak(audio: &[Vec<f32>]) -> f32 {
        audio.iter().flatten().fold(0.0f32, |peak, sample| peak.max(sample.abs()))
    }

    #[test]
    fn switching_stopped_racks_does_not_revive_the_previous_one_shot() {
        let (session, first, second) = session();
        let mut mixer = MixEngine::new(48_000.0, 128);
        mixer.monitor_only = true;
        let mut audio = vec![vec![0.0; 128]; 2];
        mixer.audition(&session, first, 36);
        mixer.render(&session, 0, 128, &mut audio);
        let initial = peak(&audio);
        assert!(initial > 0.1);
        mixer.audition(&session, second, 36);
        mixer.render(&session, 0, 128, &mut audio);
        mixer.audition(&session, first, 36);
        mixer.render(&session, 0, 128, &mut audio);
        assert!((peak(&audio) - initial).abs() < 0.001);
        mixer.end_audition();
        mixer.render(&session, 0, 128, &mut audio);
        assert!(peak(&audio) < 1e-6);
    }

    #[test]
    fn switching_racks_during_playback_preserves_other_sounding_instruments() {
        let (session, first, second) = session();
        let mut mixer = MixEngine::new(48_000.0, 128);
        let mut audio = vec![vec![0.0; 128]; 2];
        mixer.audition(&session, first, 36);
        mixer.render(&session, 0, 128, &mut audio);
        let initial = peak(&audio);
        mixer.audition(&session, second, 36);
        mixer.render(&session, 128, 128, &mut audio);
        assert!(peak(&audio) > initial * 1.8);
    }
}

#[cfg(test)]
mod long_pad_preview_tests {
    use super::*;

    #[test]
    fn preview_uses_the_selected_pad_and_applies_its_current_tuning_before_measuring() {
        let mut session = Session::default();
        let source = soundcraft_model::SourceId(900);
        session.pool.insert(source, Arc::new(SourceAudio::new(soundcraft_audio_io::AudioBuffer {
            sample_rate: 24_000, channels: vec![vec![0.25; 96_000]],
        })));
        let track = session.add_track(TrackKind::Instrument, ChannelFormat::Stereo, None);
        let mut instrument = soundcraft_model::Insert::new("drum_rack");
        instrument.pad_samples.insert(36, source);
        instrument.params.insert("pad36.tune".into(), -12.0);
        session.track_mut(track).unwrap().instrument = Some(instrument);
        let mut mixer = MixEngine::new(session.sample_rate.as_f64() as f32, 128);
        mixer.monitor_only = true;
        let frames = mixer.audition(&session, track, 36);
        assert_eq!(frames, (session.sample_rate.as_f64() * 8.0) as usize);
        assert_eq!(mixer.audition(&session, track, 37), 128);
    }
}
