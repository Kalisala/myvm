//! Intel ICH9 High Definition Audio controller (`hda`, PCI `8086:293E`),
//! virtual stereo Line-Out HDA codec, and non-blocking `cpal` audio sink.
//!
//! Supported by inbox drivers in both Linux (`snd_hda_intel`) and Windows 10/11
//! (`hdaudbus.sys` + `hdaudio.sys`). All stream BDL DMA and host audio output
//! run on a dedicated background thread so guest vCPU threads never block on
//! audio hardware (`PLAN.md` §2).

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};

use crate::bus::Bus;
use crate::guest_ram::GuestRam;
use crate::irq::IrqLine;
use crate::pci::{
    BarKind, BarSpec, ConfigSpace, Header, MsiSink, PciAddress, PciDevice, PciError, PciInterrupt,
    PciRoot, Region, Type0Function,
};
use crate::time::Clock;
use crate::MmioDevice;

/// PCI device/function `00:05.0`.
pub const DEFAULT_ADDRESS: PciAddress = PciAddress { bus: 0, device: 5, function: 0 };
/// Size of BAR0 MMIO register space (16 KiB).
pub const BAR0_SIZE: u64 = 0x4000;

const PCI_VENDOR_INTEL: u16 = 0x8086;
const PCI_DEVICE_ICH9_HDA: u16 = 0x293E;
const PCI_CLASS_HDA: u32 = 0x04_03_00;
const SUBSYSTEM_VENDOR_ID: u16 = 0x1AF4;
const SUBSYSTEM_ID: u16 = 0x1100;

// ICH9 HDA stream layout: 4 input streams (0..4) + 4 output streams (4..8).
const NUM_ISS: usize = 4;
const NUM_OSS: usize = 4;
const NUM_STREAMS: usize = NUM_ISS + NUM_OSS;
const GCAP_VALUE: u16 = ((NUM_OSS as u16) << 12) | ((NUM_ISS as u16) << 8) | 1; // 64OK=1

const SD_BASE: u64 = 0x80;
const SD_STRIDE: u64 = 0x20;
const SD_END: u64 = SD_BASE + (NUM_STREAMS as u64) * SD_STRIDE;

const SD_CTL_SRST: u32 = 1 << 0;
const SD_CTL_RUN: u32 = 1 << 1;
const SD_CTL_IOCE: u32 = 1 << 2;
const SD_STS_BCIS: u8 = 1 << 2;
const SD_STS_FIFORDY: u8 = 1 << 5;
const SD_STS_W1C_MASK: u8 = 0x1C; // DESE | FIFOE | BCIS

const INTCTL_GIE: u32 = 1 << 31;
const INTCTL_CIE: u32 = 1 << 30;
const DMA_TICK: Duration = Duration::from_millis(10);

/// Consumer of decoded 16-bit signed PCM frames from running HDA output streams.
pub trait AudioSink: Send + Sync {
    fn push_pcm_i16(&self, sample_rate: u32, channels: u16, samples: &[i16]);
}

/// Silent audio sink (used in tests or when no host audio device is available).
pub struct NullAudioSink;

impl AudioSink for NullAudioSink {
    fn push_pcm_i16(&self, _sample_rate: u32, _channels: u16, _samples: &[i16]) {}
}

/// Host audio output sink powered by `cpal` (WASAPI on Windows, ALSA on Linux).
/// Falls back silently if no audio output device can be opened.
pub struct CpalAudioSink {
    buffer: Arc<Mutex<VecDeque<f32>>>,
    host_rate: u32,
    host_channels: u16,
    _stream: Option<cpal::Stream>,
}

// SAFETY: `cpal::Stream` is kept alive inside `CpalAudioSink` only for RAII
// ownership until drop; callbacks run on `cpal`'s internal audio thread and
// communicate solely through `Arc<Mutex<VecDeque<f32>>>`.
unsafe impl Send for CpalAudioSink {}
unsafe impl Sync for CpalAudioSink {}

impl CpalAudioSink {
    /// Try to open the host's default audio output stream. Never fails fatally:
    /// if no host output device exists, returns a silent sink and logs a note.
    pub fn open_default() -> Arc<Self> {
        match Self::try_open() {
            Ok(sink) => Arc::new(sink),
            Err(reason) => {
                log::info!("hda: host audio unavailable ({reason}); running silent");
                Arc::new(Self {
                    buffer: Arc::new(Mutex::new(VecDeque::new())),
                    host_rate: 48_000,
                    host_channels: 2,
                    _stream: None,
                })
            }
        }
    }

    fn try_open() -> Result<Self, String> {
        let host = cpal::default_host();
        let device = host
            .default_output_device()
            .ok_or_else(|| "no default output device".to_owned())?;
        let supported = device
            .default_output_config()
            .map_err(|e| format!("default output config: {e}"))?;
        let host_rate = supported.sample_rate().0;
        let host_channels = supported.channels();
        let sample_format = supported.sample_format();
        let config: cpal::StreamConfig = supported.into();

        let buffer = Arc::new(Mutex::new(VecDeque::<f32>::with_capacity(
            (host_rate as usize / 4) * host_channels as usize,
        )));
        let buf_cb = Arc::clone(&buffer);
        let err_fn = |err| log::debug!("hda cpal stream error: {err}");

        let stream = match sample_format {
            cpal::SampleFormat::F32 => device.build_output_stream(
                &config,
                move |data: &mut [f32], _| fill_f32(&buf_cb, data),
                err_fn,
                None,
            ),
            cpal::SampleFormat::I16 => device.build_output_stream(
                &config,
                move |data: &mut [i16], _| {
                    let mut q = buf_cb.lock().unwrap_or_else(PoisonError::into_inner);
                    for sample in data.iter_mut() {
                        let f = q.pop_front().unwrap_or(0.0).clamp(-1.0, 1.0);
                        *sample = (f * i16::MAX as f32) as i16;
                    }
                },
                err_fn,
                None,
            ),
            cpal::SampleFormat::U16 => device.build_output_stream(
                &config,
                move |data: &mut [u16], _| {
                    let mut q = buf_cb.lock().unwrap_or_else(PoisonError::into_inner);
                    for sample in data.iter_mut() {
                        let f = q.pop_front().unwrap_or(0.0).clamp(-1.0, 1.0);
                        *sample = ((f * 0.5 + 0.5) * u16::MAX as f32) as u16;
                    }
                },
                err_fn,
                None,
            ),
            other => return Err(format!("unsupported sample format {other:?}")),
        }
        .map_err(|e| format!("build output stream: {e}"))?;

        stream.play().map_err(|e| format!("play output stream: {e}"))?;
        log::info!("hda: opened host audio output ({host_rate} Hz, {host_channels} ch, {sample_format:?})");
        Ok(Self { buffer, host_rate, host_channels, _stream: Some(stream) })
    }
}

fn fill_f32(buf: &Mutex<VecDeque<f32>>, out: &mut [f32]) {
    let mut q = buf.lock().unwrap_or_else(PoisonError::into_inner);
    for sample in out.iter_mut() {
        *sample = q.pop_front().unwrap_or(0.0);
    }
}

impl AudioSink for CpalAudioSink {
    fn push_pcm_i16(&self, sample_rate: u32, channels: u16, samples: &[i16]) {
        if self._stream.is_none() || samples.is_empty() || sample_rate == 0 || channels == 0 {
            return;
        }
        let in_ch = channels as usize;
        let out_ch = self.host_channels as usize;
        let in_frames = samples.len() / in_ch;
        if in_frames == 0 {
            return;
        }
        let out_frames = ((in_frames as u64 * u64::from(self.host_rate)) / u64::from(sample_rate)).max(1) as usize;
        let max_samples = (self.host_rate as usize / 6) * out_ch; // ~166 ms cap

        let mut q = self.buffer.lock().unwrap_or_else(PoisonError::into_inner);
        for f in 0..out_frames {
            let src_idx = (f * in_frames) / out_frames;
            let base = src_idx * in_ch;
            let left = f32::from(samples[base]) / 32768.0;
            let right = if in_ch >= 2 { f32::from(samples[base + 1]) / 32768.0 } else { left };
            for c in 0..out_ch {
                let v = if c == 0 { left } else if c == 1 { right } else { 0.0 };
                if q.len() >= max_samples {
                    q.pop_front();
                }
                q.push_back(v);
            }
        }
    }
}

/// Virtual HDA Codec 0: Root (NID 0) -> Audio Function Group (NID 1) ->
/// Stereo Output DAC (NID 2) -> Rear Line-Out Pin Complex (NID 3).
struct HdaCodec {
    afg_power: u32,
    dac_power: u32,
    dac_format: u16,
    dac_stream_chan: u8,
    dac_amp_l: u8, // bit 7 = mute, bits 6:0 = gain (0..=74)
    dac_amp_r: u8,
    pin_ctrl: u8,
    pin_cfg_default: u32,
    pin_eapd: u8,
    pin_power: u32,
}

impl HdaCodec {
    fn new() -> Self {
        Self {
            afg_power: 0,
            dac_power: 0,
            dac_format: 0x0011, // 48 kHz, 16-bit, stereo
            dac_stream_chan: 0,
            dac_amp_l: 74, // 0 dB, unmuted
            dac_amp_r: 74,
            pin_ctrl: 0x40, // OUT_EN
            pin_cfg_default: 0x0101_4010, // Rear Green Line-Out Jack, Assoc 1, Seq 0
            pin_eapd: 0x02, // EAPD enabled
            pin_power: 0,
        }
    }

    fn gain_scale(&self) -> (f32, f32) {
        let to_scale = |amp: u8| {
            if amp & 0x80 != 0 {
                0.0
            } else {
                let step = f32::from(amp & 0x7F).min(74.0);
                step / 74.0
            }
        };
        (to_scale(self.dac_amp_l), to_scale(self.dac_amp_r))
    }

    /// Execute one 32-bit HDA codec verb (`cad:4 | nid:8 | verb+payload:20`).
    fn exec_verb(&mut self, cmd: u32) -> Option<u32> {
        let cad = (cmd >> 28) & 0x0F;
        if cad != 0 {
            return None; // Only codec address 0 is populated.
        }
        let nid = ((cmd >> 20) & 0xFF) as u8;
        let payload20 = cmd & 0x000F_FFFF;

        // 4-bit verbs have bits [19:16] in {2, 3, A, B}; 12-bit verbs use [19:8].
        let top4 = (payload20 >> 16) & 0x0F;
        let resp = match top4 {
            0x2 => {
                // SET_STREAM_FORMAT (16-bit payload)
                if nid == 2 {
                    self.dac_format = (payload20 & 0xFFFF) as u16;
                }
                0
            }
            0xA => {
                // GET_STREAM_FORMAT
                if nid == 2 { u32::from(self.dac_format) } else { 0 }
            }
            0x3 => {
                // SET_AMP_GAIN_MUTE
                if nid == 2 {
                    let set_out = (payload20 >> 15) & 1 != 0;
                    let set_l = (payload20 >> 13) & 1 != 0;
                    let set_r = (payload20 >> 12) & 1 != 0;
                    let val = (payload20 & 0xFF) as u8;
                    if set_out {
                        if set_l {
                            self.dac_amp_l = val;
                        }
                        if set_r {
                            self.dac_amp_r = val;
                        }
                    }
                }
                0
            }
            0xB => {
                // GET_AMP_GAIN_MUTE
                if nid == 2 {
                    let get_l = (payload20 >> 13) & 1 != 0;
                    u32::from(if get_l { self.dac_amp_l } else { self.dac_amp_r })
                } else {
                    0
                }
            }
            _ => {
                let verb = (payload20 >> 8) & 0xFFF;
                let param = (payload20 & 0xFF) as u8;
                self.exec_12bit_verb(nid, verb, param)
            }
        };
        Some(resp)
    }

    fn exec_12bit_verb(&mut self, nid: u8, verb: u32, param: u8) -> u32 {
        match verb {
            0xF00 => self.get_parameter(nid, param),
            0xF02 => {
                // GET_CONNECT_LIST
                if nid == 3 && param == 0 { 0x0000_0002 } else { 0 }
            }
            0xF05 => {
                // GET_POWER_STATE
                let p = match nid {
                    1 => self.afg_power,
                    2 => self.dac_power,
                    3 => self.pin_power,
                    _ => 0,
                };
                p | (p << 4) // actual = set
            }
            0x705 => {
                // SET_POWER_STATE
                let p = u32::from(param & 0x0F);
                match nid {
                    1 => self.afg_power = p,
                    2 => self.dac_power = p,
                    3 => self.pin_power = p,
                    _ => {}
                }
                0
            }
            0xF06 => {
                if nid == 2 { u32::from(self.dac_stream_chan) } else { 0 }
            }
            0x706 => {
                if nid == 2 {
                    self.dac_stream_chan = param;
                }
                0
            }
            0xF07 => {
                if nid == 3 { u32::from(self.pin_ctrl) } else { 0 }
            }
            0x707 => {
                if nid == 3 {
                    self.pin_ctrl = param;
                }
                0
            }
            0xF09 => {
                // GET_PIN_SENSE: bit 31 = Presence Detect (plugged in)
                if nid == 3 { 0x8000_0000 } else { 0 }
            }
            0xF0C => {
                if nid == 3 { u32::from(self.pin_eapd) } else { 0 }
            }
            0x70C => {
                if nid == 3 {
                    self.pin_eapd = param;
                }
                0
            }
            0xF1C => {
                if nid == 3 { self.pin_cfg_default } else { 0 }
            }
            0x71C..=0x71F => {
                if nid == 3 {
                    let shift = (verb - 0x71C) * 8;
                    self.pin_cfg_default =
                        (self.pin_cfg_default & !(0xFF << shift)) | (u32::from(param) << shift);
                }
                0
            }
            0xF20 => (u32::from(SUBSYSTEM_VENDOR_ID) << 16) | u32::from(SUBSYSTEM_ID),
            0x7FF => {
                // Function reset
                if nid == 1 {
                    *self = Self::new();
                }
                0
            }
            _ => 0,
        }
    }

    fn get_parameter(&self, nid: u8, param: u8) -> u32 {
        match (nid, param) {
            // Root node (NID 0)
            (0, 0x00) => 0x1AF4_0012, // Vendor/Device ID
            (0, 0x02) => 0x0010_0101, // Revision ID (HDA 1.0)
            (0, 0x04) => (1 << 16) | 1, // 1 subordinate node starting at NID 1
            // Audio Function Group (NID 1)
            (1, 0x04) => (2 << 16) | 2, // 2 widgets starting at NID 2 (DAC + Pin)
            (1, 0x05) => 0x0000_0001, // Audio Function Group
            (1, 0x08) => 0x0001_0001, // Audio Function Group Caps
            (1, 0x0A) => 0x000E_007F, // 16/20/24-bit, 8..48 kHz (incl. 44.1 & 48 kHz)
            (1, 0x0B) => 0x0000_0001, // PCM format
            (1, 0x0F) => 0x0000_0009, // D0 | D3 power states
            (1, 0x12) => 0x8005_4A4A, // Output Amp Caps: mute, 74 steps, 1 dB step
            // Audio Output DAC (NID 2)
            (2, 0x09) => 0x0000_0405, // Audio Output, Format Override, Out Amp, Stereo
            (2, 0x0A) => 0x000E_007F, // 16/20/24-bit, 8..48 kHz
            (2, 0x0B) => 0x0000_0001, // PCM
            (2, 0x0F) => 0x0000_0009, // D0 | D3
            (2, 0x12) => 0x8005_4A4A, // Output Amp Caps
            // Line-Out Pin Complex (NID 3)
            (3, 0x09) => 0x0040_0101, // Pin Complex, Conn List, Stereo
            (3, 0x0C) => 0x0000_0014, // Output Capable | Presence Detect Capable
            (3, 0x0E) => 0x0000_0001, // 1 connection entry
            (3, 0x0F) => 0x0000_0009, // D0 | D3
            _ => 0,
        }
    }
}

#[derive(Clone, Copy)]
struct StreamReg {
    ctl: u32, // 24-bit SD_CTL
    sts: u8,  // SD_STS
    lpib: u32,
    cbl: u32,
    lvi: u16,
    fmt: u16,
    bdpl: u32,
    bdpu: u32,
    /// Fractional byte remainder carried across ticks for smooth pacing.
    byte_frac: f64,
}

impl Default for StreamReg {
    fn default() -> Self {
        Self {
            ctl: 0,
            sts: SD_STS_FIFORDY,
            lpib: 0,
            cbl: 0,
            lvi: 0,
            fmt: 0x0011,
            bdpl: 0,
            bdpu: 0,
            byte_frac: 0.0,
        }
    }
}

impl StreamReg {
    fn reset(&mut self) {
        self.ctl &= SD_CTL_SRST;
        self.sts = SD_STS_FIFORDY;
        self.lpib = 0;
        self.byte_frac = 0.0;
    }

    fn decode_format(&self) -> (u32, u16, usize) {
        let base = if (self.fmt >> 14) & 1 != 0 { 44_100 } else { 48_000 };
        let mult = (((self.fmt >> 11) & 0x7) + 1) as u32;
        let div = (((self.fmt >> 8) & 0x7) + 1) as u32;
        let rate = (base * mult) / div;
        let bytes_per_sample = match (self.fmt >> 4) & 0x7 {
            0 => 1,
            1 => 2,
            _ => 4,
        };
        let channels = (self.fmt & 0x0F) + 1;
        (rate.max(8_000), channels, bytes_per_sample)
    }

    fn bdl_base(&self) -> u64 {
        u64::from(self.bdpl) | (u64::from(self.bdpu) << 32)
    }
}

struct State {
    gctl: u32,
    wakeen: u16,
    statests: u16,
    gsts: u16,
    intctl: u32,
    ssync: u32,

    corblbase: u32,
    corbubase: u32,
    corbwp: u16,
    corbrp: u16,
    corbctl: u8,
    corbsts: u8,
    corbsize: u8,

    rirblbase: u32,
    rirbubase: u32,
    rirbwp: u16,
    rintcnt: u16,
    rirbctl: u8,
    rirbsts: u8,
    rirbsize: u8,

    icw: u32,
    irr: u32,
    ics: u16,

    dplbase: u32,
    dpubase: u32,

    streams: [StreamReg; NUM_STREAMS],
    codec: HdaCodec,
}

impl State {
    fn new() -> Self {
        Self {
            gctl: 0,
            wakeen: 0,
            statests: 0,
            gsts: 0,
            intctl: 0,
            ssync: 0,
            corblbase: 0,
            corbubase: 0,
            corbwp: 0,
            corbrp: 0,
            corbctl: 0,
            corbsts: 0,
            corbsize: 0x42, // 256 entries supported and active
            rirblbase: 0,
            rirbubase: 0,
            rirbwp: 0,
            rintcnt: 0,
            rirbctl: 0,
            rirbsts: 0,
            rirbsize: 0x42, // 256 entries supported and active
            icw: 0,
            irr: 0,
            ics: 0,
            dplbase: 0,
            dpubase: 0,
            streams: [StreamReg::default(); NUM_STREAMS],
            codec: HdaCodec::new(),
        }
    }

    fn corb_entries(&self) -> u16 {
        match self.corbsize & 0x03 {
            0 => 2,
            1 => 16,
            _ => 256,
        }
    }

    fn rirb_entries(&self) -> u16 {
        match self.rirbsize & 0x03 {
            0 => 2,
            1 => 16,
            _ => 256,
        }
    }

    fn controller_reset(&mut self) {
        self.wakeen = 0;
        self.statests = 0x0001; // Codec 0 present!
        self.gsts = 0;
        self.intctl = 0;
        self.ssync = 0;
        self.corbwp = 0;
        self.corbrp = 0;
        self.corbctl = 0;
        self.corbsts = 0;
        self.rirbwp = 0;
        self.rirbctl = 0;
        self.rirbsts = 0;
        self.ics = 0;
        self.streams = [StreamReg::default(); NUM_STREAMS];
        self.codec = HdaCodec::new();
    }

    fn intsts(&self) -> u32 {
        let mut sts = 0u32;
        for (i, sd) in self.streams.iter().enumerate() {
            if (sd.sts & SD_STS_W1C_MASK) != 0 {
                sts |= 1 << i;
            }
        }
        let rirb_int = (self.rirbsts & 1) != 0;
        let state_int = (self.statests & self.wakeen) != 0;
        if rirb_int || state_int {
            sts |= INTCTL_CIE;
        }
        if sts != 0 {
            sts |= INTCTL_GIE;
        }
        sts
    }

    fn irq_asserted(&self) -> bool {
        if (self.intctl & INTCTL_GIE) == 0 {
            return false;
        }
        let mut active = false;
        if (self.intctl & INTCTL_CIE) != 0
            && (((self.rirbsts & 1) != 0 && (self.rirbctl & 1) != 0)
                || (self.statests & self.wakeen) != 0)
        {
            active = true;
        }
        for (i, sd) in self.streams.iter().enumerate() {
            if (self.intctl & (1 << i)) != 0
                && (sd.ctl & SD_CTL_IOCE) != 0
                && (sd.sts & SD_STS_BCIS) != 0
            {
                active = true;
            }
        }
        active
    }

    fn process_corb(&mut self, ram: &dyn GuestRam) -> bool {
        if (self.corbctl & 0x02) == 0 || (self.gctl & 1) == 0 {
            return false;
        }
        let corb_base = u64::from(self.corblbase) | (u64::from(self.corbubase) << 32);
        let rirb_base = u64::from(self.rirblbase) | (u64::from(self.rirbubase) << 32);
        let corb_n = self.corb_entries();
        let rirb_n = self.rirb_entries();
        let mut pushed = false;

        for _ in 0..corb_n {
            if self.corbrp == self.corbwp {
                break;
            }
            self.corbrp = (self.corbrp + 1) % corb_n;
            let mut raw = [0u8; 4];
            if corb_base == 0 || !ram.read(corb_base + u64::from(self.corbrp) * 4, &mut raw) {
                break;
            }
            let cmd = u32::from_le_bytes(raw);
            if let Some(resp) = self.codec.exec_verb(cmd)
                && (self.rirbctl & 0x02) != 0
                && rirb_base != 0
            {
                self.rirbwp = (self.rirbwp + 1) % rirb_n;
                let mut entry = [0u8; 8];
                entry[0..4].copy_from_slice(&resp.to_le_bytes());
                entry[4..8].copy_from_slice(&0u32.to_le_bytes()); // CAD = 0, solicited
                let _ = ram.write(rirb_base + u64::from(self.rirbwp) * 8, &entry);
                self.rirbsts |= 0x01; // RINTFL
                pushed = true;
            }
        }
        pushed
    }
}

struct HdaCore {
    state: Mutex<State>,
    ram: Arc<dyn GuestRam>,
    clock: Arc<dyn Clock>,
    irq: PciInterrupt,
    sink: Arc<dyn AudioSink>,
}

impl HdaCore {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn update_irq(&self, pulse_msi: bool, asserted: bool) {
        if self.irq.msi_enabled() {
            if pulse_msi && asserted {
                self.irq.trigger();
            }
        } else {
            self.irq.set_level(asserted);
        }
    }

    fn read_byte(&self, st: &State, offset: u64) -> u8 {
        match offset {
            0x00 => (GCAP_VALUE & 0xFF) as u8,
            0x01 => (GCAP_VALUE >> 8) as u8,
            0x02 => 0x00, // VMIN
            0x03 => 0x01, // VMAJ = 1.0
            0x04 => 0x3C, // OUTPAY lo
            0x05 => 0x00,
            0x06 => 0x1D, // INPAY lo
            0x07 => 0x00,
            0x08..=0x0B => st.gctl.to_le_bytes()[(offset - 0x08) as usize],
            0x0C..=0x0D => st.wakeen.to_le_bytes()[(offset - 0x0C) as usize],
            0x0E..=0x0F => st.statests.to_le_bytes()[(offset - 0x0E) as usize],
            0x10..=0x11 => st.gsts.to_le_bytes()[(offset - 0x10) as usize],
            0x20..=0x23 => st.intctl.to_le_bytes()[(offset - 0x20) as usize],
            0x24..=0x27 => st.intsts().to_le_bytes()[(offset - 0x24) as usize],
            0x30..=0x33 | 0x2030..=0x2033 => {
                // 24 MHz wall clock counter.
                let walclk = ((self.clock.now().as_nanos() * 24) / 1000) as u32;
                walclk.to_le_bytes()[(offset & 3) as usize]
            }
            0x38..=0x3B => st.ssync.to_le_bytes()[(offset - 0x38) as usize],
            0x40..=0x43 => st.corblbase.to_le_bytes()[(offset - 0x40) as usize],
            0x44..=0x47 => st.corbubase.to_le_bytes()[(offset - 0x44) as usize],
            0x48..=0x49 => st.corbwp.to_le_bytes()[(offset - 0x48) as usize],
            0x4A..=0x4B => st.corbrp.to_le_bytes()[(offset - 0x4A) as usize],
            0x4C => st.corbctl,
            0x4D => st.corbsts,
            0x4E => st.corbsize,
            0x50..=0x53 => st.rirblbase.to_le_bytes()[(offset - 0x50) as usize],
            0x54..=0x57 => st.rirbubase.to_le_bytes()[(offset - 0x54) as usize],
            0x58..=0x59 => st.rirbwp.to_le_bytes()[(offset - 0x58) as usize],
            0x5A..=0x5B => st.rintcnt.to_le_bytes()[(offset - 0x5A) as usize],
            0x5C => st.rirbctl,
            0x5D => st.rirbsts,
            0x5E => st.rirbsize,
            0x60..=0x63 => st.icw.to_le_bytes()[(offset - 0x60) as usize],
            0x64..=0x67 => st.irr.to_le_bytes()[(offset - 0x64) as usize],
            0x68..=0x69 => st.ics.to_le_bytes()[(offset - 0x68) as usize],
            0x70..=0x73 => st.dplbase.to_le_bytes()[(offset - 0x70) as usize],
            0x74..=0x77 => st.dpubase.to_le_bytes()[(offset - 0x74) as usize],
            SD_BASE..SD_END => {
                let idx = ((offset - SD_BASE) / SD_STRIDE) as usize;
                let reg = (offset - SD_BASE) % SD_STRIDE;
                let sd = &st.streams[idx];
                match reg {
                    0x00..=0x02 => sd.ctl.to_le_bytes()[reg as usize],
                    0x03 => sd.sts,
                    0x04..=0x07 => sd.lpib.to_le_bytes()[(reg - 0x04) as usize],
                    0x08..=0x0B => sd.cbl.to_le_bytes()[(reg - 0x08) as usize],
                    0x0C..=0x0D => sd.lvi.to_le_bytes()[(reg - 0x0C) as usize],
                    0x10 => 0x00, // FIFOS = 0x0100 (256 bytes)
                    0x11 => 0x01,
                    0x12..=0x13 => sd.fmt.to_le_bytes()[(reg - 0x12) as usize],
                    0x18..=0x1B => sd.bdpl.to_le_bytes()[(reg - 0x18) as usize],
                    0x1C..=0x1F => sd.bdpu.to_le_bytes()[(reg - 0x1C) as usize],
                    _ => 0,
                }
            }
            _ => 0,
        }
    }

    fn write_bytes(&self, offset: u64, data: &[u8]) {
        let (pulse_msi, asserted) = {
            let mut st = self.lock();
            let mut trigger_corb = false;
            let mut new_int = false;

            for (i, &b) in data.iter().enumerate() {
                let off = offset + i as u64;
                match off {
                    0x08..=0x0B => {
                        let old_crst = st.gctl & 1;
                        let mut bytes = st.gctl.to_le_bytes();
                        bytes[(off - 0x08) as usize] = b;
                        st.gctl = u32::from_le_bytes(bytes);
                        if old_crst == 0 && (st.gctl & 1) != 0 {
                            st.controller_reset();
                        } else if old_crst != 0 && (st.gctl & 1) == 0 {
                            st.corbctl = 0;
                            st.rirbctl = 0;
                            for sd in &mut st.streams {
                                sd.ctl &= !SD_CTL_RUN;
                            }
                        }
                    }
                    0x0C..=0x0D => {
                        let mut bytes = st.wakeen.to_le_bytes();
                        bytes[(off - 0x0C) as usize] = b;
                        st.wakeen = u16::from_le_bytes(bytes);
                    }
                    0x0E..=0x0F => {
                        let mut clear = [0u8; 2];
                        clear[(off - 0x0E) as usize] = b;
                        st.statests &= !u16::from_le_bytes(clear);
                    }
                    0x10..=0x11 => {
                        let mut clear = [0u8; 2];
                        clear[(off - 0x10) as usize] = b;
                        st.gsts &= !u16::from_le_bytes(clear);
                    }
                    0x20..=0x23 => {
                        let mut bytes = st.intctl.to_le_bytes();
                        bytes[(off - 0x20) as usize] = b;
                        st.intctl = u32::from_le_bytes(bytes);
                    }
                    0x38..=0x3B => {
                        let mut bytes = st.ssync.to_le_bytes();
                        bytes[(off - 0x38) as usize] = b;
                        st.ssync = u32::from_le_bytes(bytes);
                    }
                    0x40..=0x43 => {
                        let mut bytes = st.corblbase.to_le_bytes();
                        bytes[(off - 0x40) as usize] = b;
                        st.corblbase = u32::from_le_bytes(bytes) & !0x7F;
                    }
                    0x44..=0x47 => {
                        let mut bytes = st.corbubase.to_le_bytes();
                        bytes[(off - 0x44) as usize] = b;
                        st.corbubase = u32::from_le_bytes(bytes);
                    }
                    0x48..=0x49 => {
                        let mut bytes = st.corbwp.to_le_bytes();
                        bytes[(off - 0x48) as usize] = b;
                        st.corbwp = u16::from_le_bytes(bytes) & 0x00FF;
                        trigger_corb = true;
                    }
                    0x4A..=0x4B => {
                        let mut bytes = st.corbrp.to_le_bytes();
                        bytes[(off - 0x4A) as usize] = b;
                        let val = u16::from_le_bytes(bytes);
                        if val & 0x8000 != 0 {
                            st.corbrp = 0x8000;
                        } else {
                            st.corbrp &= !0x8000;
                        }
                    }
                    0x4C => {
                        st.corbctl = b & 0x03;
                        if b & 0x02 != 0 {
                            trigger_corb = true;
                        }
                    }
                    0x4D => st.corbsts &= !b,
                    0x4E => st.corbsize = (st.corbsize & 0xF0) | (b & 0x03),
                    0x50..=0x53 => {
                        let mut bytes = st.rirblbase.to_le_bytes();
                        bytes[(off - 0x50) as usize] = b;
                        st.rirblbase = u32::from_le_bytes(bytes) & !0x7F;
                    }
                    0x54..=0x57 => {
                        let mut bytes = st.rirbubase.to_le_bytes();
                        bytes[(off - 0x54) as usize] = b;
                        st.rirbubase = u32::from_le_bytes(bytes);
                    }
                    0x58..=0x59 => {
                        let mut bytes = [0u8; 2];
                        bytes[(off - 0x58) as usize] = b;
                        if u16::from_le_bytes(bytes) & 0x8000 != 0 {
                            st.rirbwp = 0;
                        }
                    }
                    0x5A..=0x5B => {
                        let mut bytes = st.rintcnt.to_le_bytes();
                        bytes[(off - 0x5A) as usize] = b;
                        st.rintcnt = u16::from_le_bytes(bytes) & 0x00FF;
                    }
                    0x5C => st.rirbctl = b & 0x07,
                    0x5D => st.rirbsts &= !(b & 0x05),
                    0x5E => st.rirbsize = (st.rirbsize & 0xF0) | (b & 0x03),
                    0x60..=0x63 => {
                        let mut bytes = st.icw.to_le_bytes();
                        bytes[(off - 0x60) as usize] = b;
                        st.icw = u32::from_le_bytes(bytes);
                    }
                    0x68..=0x69 => {
                        let mut bytes = [0u8; 2];
                        bytes[(off - 0x68) as usize] = b;
                        let val = u16::from_le_bytes(bytes);
                        if val & 0x02 != 0 {
                            st.ics &= !0x02; // W1C IRV
                        }
                        if val & 0x01 != 0 {
                            // ICB: execute immediate verb immediately.
                            let cmd = st.icw;
                            if let Some(resp) = st.codec.exec_verb(cmd) {
                                st.irr = resp;
                                st.ics = 0x02; // IRV=1, ICB=0
                            } else {
                                st.ics = 0x00;
                            }
                        }
                    }
                    0x70..=0x73 => {
                        let mut bytes = st.dplbase.to_le_bytes();
                        bytes[(off - 0x70) as usize] = b;
                        st.dplbase = u32::from_le_bytes(bytes) & !0x7E;
                    }
                    0x74..=0x77 => {
                        let mut bytes = st.dpubase.to_le_bytes();
                        bytes[(off - 0x74) as usize] = b;
                        st.dpubase = u32::from_le_bytes(bytes);
                    }
                    SD_BASE..SD_END => {
                        let idx = ((off - SD_BASE) / SD_STRIDE) as usize;
                        let reg = (off - SD_BASE) % SD_STRIDE;
                        let sd = &mut st.streams[idx];
                        match reg {
                            0x00..=0x02 => {
                                let old_srst = sd.ctl & SD_CTL_SRST;
                                let mut bytes = sd.ctl.to_le_bytes();
                                bytes[reg as usize] = b;
                                sd.ctl = u32::from_le_bytes(bytes) & 0x00FF_FFFF;
                                if old_srst == 0 && (sd.ctl & SD_CTL_SRST) != 0 {
                                    sd.reset();
                                }
                            }
                            0x03 => {
                                sd.sts &= !(b & SD_STS_W1C_MASK);
                                sd.sts |= SD_STS_FIFORDY;
                            }
                            0x08..=0x0B => {
                                let mut bytes = sd.cbl.to_le_bytes();
                                bytes[(reg - 0x08) as usize] = b;
                                sd.cbl = u32::from_le_bytes(bytes);
                            }
                            0x0C..=0x0D => {
                                let mut bytes = sd.lvi.to_le_bytes();
                                bytes[(reg - 0x0C) as usize] = b;
                                sd.lvi = u16::from_le_bytes(bytes) & 0x00FF;
                            }
                            0x12..=0x13 => {
                                let mut bytes = sd.fmt.to_le_bytes();
                                bytes[(reg - 0x12) as usize] = b;
                                sd.fmt = u16::from_le_bytes(bytes);
                            }
                            0x18..=0x1B => {
                                let mut bytes = sd.bdpl.to_le_bytes();
                                bytes[(reg - 0x18) as usize] = b;
                                sd.bdpl = u32::from_le_bytes(bytes) & !0x7F;
                            }
                            0x1C..=0x1F => {
                                let mut bytes = sd.bdpu.to_le_bytes();
                                bytes[(reg - 0x1C) as usize] = b;
                                sd.bdpu = u32::from_le_bytes(bytes);
                            }
                            _ => {}
                        }
                    }
                    _ => {}
                }
            }

            if trigger_corb && st.process_corb(self.ram.as_ref()) {
                new_int = true;
            }
            let asserted = st.irq_asserted();
            (new_int && asserted, asserted)
        };
        self.update_irq(pulse_msi, asserted);
    }

    /// Advance running output streams by `dt`, read PCM from guest BDL buffers,
    /// update `LPIB` and DMA Position Buffer, and raise `BCIS` interrupts.
    fn tick_dma(&self, dt: Duration) {
        let mut audio_batches: Vec<(u32, u16, Vec<i16>)> = Vec::new();
        let (pulse_msi, asserted) = {
            let mut st = self.lock();
            if (st.gctl & 1) == 0 {
                return;
            }
            let (gain_l, gain_r) = st.codec.gain_scale();
            let dpl_en = (st.dplbase & 1) != 0;
            let dp_base = u64::from(st.dplbase & !0x7F) | (u64::from(st.dpubase) << 32);
            let mut new_bcis = false;

            for idx in NUM_ISS..NUM_STREAMS {
                let sd = &mut st.streams[idx];
                if (sd.ctl & SD_CTL_RUN) == 0 || (sd.ctl & SD_CTL_SRST) != 0 || sd.cbl == 0 {
                    continue;
                }
                let (rate, channels, bps) = sd.decode_format();
                let frame_bytes = (channels as usize) * bps;
                let exact_bytes = f64::from(rate) * (frame_bytes as f64) * dt.as_secs_f64() + sd.byte_frac;
                let frames_to_read = (exact_bytes / (frame_bytes as f64)).floor() as usize;
                let bytes_to_read = frames_to_read * frame_bytes;
                sd.byte_frac = (exact_bytes - bytes_to_read as f64).max(0.0);
                if bytes_to_read == 0 {
                    continue;
                }

                let bdl_base = sd.bdl_base();
                let bdl_count = usize::from(sd.lvi) + 1;
                let (pcm_bytes, crossed_ioc) = if bdl_base != 0 {
                    read_bdl_slice(
                        self.ram.as_ref(),
                        bdl_base,
                        bdl_count,
                        sd.cbl as usize,
                        sd.lpib as usize,
                        bytes_to_read,
                    )
                } else {
                    (Vec::new(), false)
                };

                sd.lpib = ((u64::from(sd.lpib) + bytes_to_read as u64) % u64::from(sd.cbl)) as u32;
                if dpl_en && dp_base != 0 {
                    let _ = self.ram.write(dp_base + (idx as u64) * 8, &sd.lpib.to_le_bytes());
                }
                if crossed_ioc {
                    sd.sts |= SD_STS_BCIS;
                    if (sd.ctl & SD_CTL_IOCE) != 0 {
                        new_bcis = true;
                    }
                }

                if !pcm_bytes.is_empty() {
                    let samples = decode_pcm_to_i16(&pcm_bytes, channels, bps, gain_l, gain_r);
                    if !samples.is_empty() {
                        audio_batches.push((rate, channels, samples));
                    }
                }
            }

            let asserted = st.irq_asserted();
            (new_bcis && asserted, asserted)
        };

        // Push audio outside the device lock so MMIO accesses never contend with audio.
        for (rate, channels, samples) in audio_batches {
            self.sink.push_pcm_i16(rate, channels, &samples);
        }
        if pulse_msi {
            self.update_irq(true, asserted);
        }
    }
}

/// Read `len` cyclic bytes starting at `offset` in the stream's Buffer Descriptor List.
/// Returns `(bytes, crossed_ioc)` where `crossed_ioc` is true if any BDL entry
/// with IOC=1 completed during this read.
fn read_bdl_slice(
    ram: &dyn GuestRam,
    bdl_base: u64,
    bdl_count: usize,
    cbl: usize,
    start_offset: usize,
    len: usize,
) -> (Vec<u8>, bool) {
    let mut entries = Vec::with_capacity(bdl_count.min(256));
    let mut total_bdl = 0usize;
    for i in 0..bdl_count.min(256) {
        let mut raw = [0u8; 16];
        if !ram.read(bdl_base + (i as u64) * 16, &mut raw) {
            break;
        }
        let addr = u64::from_le_bytes(raw[0..8].try_into().unwrap());
        let elen = u32::from_le_bytes(raw[8..12].try_into().unwrap()) as usize;
        let ioc = (u32::from_le_bytes(raw[12..16].try_into().unwrap()) & 1) != 0;
        if elen > 0 {
            entries.push((addr, elen, ioc));
            total_bdl += elen;
        }
    }
    if entries.is_empty() || total_bdl == 0 || cbl == 0 {
        return (Vec::new(), false);
    }

    let mut out = vec![0u8; len];
    let mut written = 0usize;
    let mut pos = start_offset % cbl;
    let mut crossed_ioc = false;

    while written < len {
        // Locate BDL entry containing `pos`.
        let mut acc = 0usize;
        let mut found = None;
        for &(addr, elen, ioc) in &entries {
            if pos < acc + elen {
                found = Some((addr, elen, ioc, pos - acc));
                break;
            }
            acc += elen;
        }
        let Some((addr, elen, ioc, in_entry)) = found else {
            break;
        };
        let avail_entry = elen - in_entry;
        let avail_cbl = cbl - pos;
        let take = (len - written).min(avail_entry).min(avail_cbl);
        let _ = ram.read(addr + in_entry as u64, &mut out[written..written + take]);
        written += take;
        pos = (pos + take) % cbl;
        if ioc && (in_entry + take >= elen || pos == 0) {
            crossed_ioc = true;
        }
    }

    out.truncate(written);
    (out, crossed_ioc)
}

fn decode_pcm_to_i16(raw: &[u8], channels: u16, bps: usize, gain_l: f32, gain_r: f32) -> Vec<i16> {
    let ch = channels.max(1) as usize;
    let mut out = Vec::with_capacity(raw.len() / bps.max(1));
    match bps {
        2 => {
            let (chunks, _) = raw.as_chunks::<2>();
            for (i, &pair) in chunks.iter().enumerate() {
                let s = i16::from_le_bytes(pair);
                let g = if (i % ch) == 0 { gain_l } else { gain_r };
                out.push((f32::from(s) * g) as i16);
            }
        }
        4 => {
            let (chunks, _) = raw.as_chunks::<4>();
            for (i, &quad) in chunks.iter().enumerate() {
                let s = (i32::from_le_bytes(quad) >> 16) as i16;
                let g = if (i % ch) == 0 { gain_l } else { gain_r };
                out.push((f32::from(s) * g) as i16);
            }
        }
        1 => {
            for (i, &b) in raw.iter().enumerate() {
                let s = (i16::from(b) - 128) << 8;
                let g = if (i % ch) == 0 { gain_l } else { gain_r };
                out.push((f32::from(s) * g) as i16);
            }
        }
        _ => {}
    }
    out
}

struct HdaMmio(Arc<HdaCore>);

impl MmioDevice for HdaMmio {
    fn read(&self, offset: u64, data: &mut [u8]) {
        let st = self.0.lock();
        for (i, byte) in data.iter_mut().enumerate() {
            *byte = self.0.read_byte(&st, offset + i as u64);
        }
    }

    fn write(&self, offset: u64, data: &[u8]) {
        self.0.write_bytes(offset, data);
    }
}

/// Intel ICH9 High Definition Audio PCI device (`00:05.0`).
pub struct IntelHda {
    #[allow(dead_code)]
    core: Arc<HdaCore>,
    stop: Arc<AtomicBool>,
    dma_thread: Option<JoinHandle<()>>,
}

impl IntelHda {
    /// Attach an Intel ICH9 HDA controller using the default host `cpal` audio
    /// output (falls back silently if no host audio device is present).
    pub fn new(
        bus: Arc<Bus>,
        root: &PciRoot,
        address: PciAddress,
        ram: Arc<dyn GuestRam>,
        clock: Arc<dyn Clock>,
        intx: Arc<dyn IrqLine>,
        msi_sink: Option<MsiSink>,
    ) -> Result<Arc<Self>, PciError> {
        let sink: Arc<dyn AudioSink> = CpalAudioSink::open_default();
        Self::new_with_sink(bus, root, address, ram, clock, intx, msi_sink, sink)
    }

    /// Attach an Intel ICH9 HDA controller with a custom [`AudioSink`] (e.g.
    /// [`NullAudioSink`] or a capture sink in unit tests).
    #[allow(clippy::too_many_arguments)]
    pub fn new_with_sink(
        bus: Arc<Bus>,
        root: &PciRoot,
        address: PciAddress,
        ram: Arc<dyn GuestRam>,
        clock: Arc<dyn Clock>,
        intx: Arc<dyn IrqLine>,
        msi_sink: Option<MsiSink>,
        sink: Arc<dyn AudioSink>,
    ) -> Result<Arc<Self>, PciError> {
        let mut config = ConfigSpace::new(&Header {
            vendor_id: PCI_VENDOR_INTEL,
            device_id: PCI_DEVICE_ICH9_HDA,
            class_code: PCI_CLASS_HDA,
            revision: 0x03,
            subsystem_vendor_id: SUBSYSTEM_VENDOR_ID,
            subsystem_id: SUBSYSTEM_ID,
            multifunction: false,
        });
        config.set_interrupt_pin(1); // INTA#
        config
            .define_bar(0, BarSpec { kind: BarKind::Mem32, size: BAR0_SIZE, prefetchable: false })
            .expect("valid HDA BAR0");
        // ICH6/ICH9 TCSEL (Traffic Class Select) at config offset 0x44.
        config.define_register(0x44, 1, 0x00, 0x07);
        let pm_off = config
            .add_capability(0x01, &[0x42, 0xC8, 0x00, 0x00, 0x00, 0x00])
            .expect("PM cap fits");
        config.set_writable(pm_off + 4, 2, 0x0003);
        let msi_off = config.add_msi_capability().expect("MSI cap fits");

        let core = Arc::new(HdaCore {
            state: Mutex::new(State::new()),
            ram,
            clock,
            irq: PciInterrupt::new(intx, msi_sink),
            sink,
        });

        let mut func = Type0Function::new(bus, config);
        func.bind_bar(0, Region::Mmio(Arc::new(HdaMmio(Arc::clone(&core)))))
            .expect("bind HDA BAR0");
        let func = Arc::new(func);
        core.irq.bind_msi(&func, msi_off);
        root.attach(address, func as Arc<dyn PciDevice>)?;

        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let core_bg = Arc::clone(&core);
        let dma_thread = thread::Builder::new()
            .name("myvm-hda-dma".into())
            .spawn(move || {
                let mut last = Instant::now();
                while !stop_bg.load(Ordering::Acquire) {
                    thread::sleep(DMA_TICK);
                    let now = Instant::now();
                    let dt = now.saturating_duration_since(last).min(Duration::from_millis(50));
                    last = now;
                    core_bg.tick_dma(dt);
                }
            })
            .ok();

        Ok(Arc::new(Self { core, stop, dma_thread }))
    }

    /// Manually advance stream DMA by `dt` (deterministic helper for unit tests).
    #[cfg(test)]
    fn tick_for_test(&self, dt: Duration) {
        self.core.tick_dma(dt);
    }
}

impl Drop for IntelHda {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.dma_thread.take() {
            let _ = handle.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ManualClock;

    struct VecRam(Mutex<Vec<u8>>);
    impl VecRam {
        fn new(size: usize) -> Arc<Self> {
            Arc::new(Self(Mutex::new(vec![0u8; size])))
        }
    }
    impl GuestRam for VecRam {
        fn read(&self, gpa: u64, dst: &mut [u8]) -> bool {
            let mem = self.0.lock().unwrap();
            let end = gpa as usize + dst.len();
            if end > mem.len() {
                return false;
            }
            dst.copy_from_slice(&mem[gpa as usize..end]);
            true
        }
        fn write(&self, gpa: u64, src: &[u8]) -> bool {
            let mut mem = self.0.lock().unwrap();
            let end = gpa as usize + src.len();
            if end > mem.len() {
                return false;
            }
            mem[gpa as usize..end].copy_from_slice(src);
            true
        }
    }

    struct SpyIrq(AtomicBool);
    impl IrqLine for SpyIrq {
        fn set_level(&self, asserted: bool) {
            self.0.store(asserted, Ordering::SeqCst);
        }
    }

    struct CaptureSink(Mutex<Vec<i16>>);
    impl AudioSink for CaptureSink {
        fn push_pcm_i16(&self, _rate: u32, _ch: u16, samples: &[i16]) {
            self.0.lock().unwrap().extend_from_slice(samples);
        }
    }

    #[test]
    fn hda_corb_rirb_discovers_codec_and_streams_bdl_pcm_with_bcis_irq() {
        let bus = Arc::new(Bus::new());
        let root = PciRoot::new();
        let ram = VecRam::new(0x20_000);
        let clock = Arc::new(ManualClock::new());
        let irq = Arc::new(SpyIrq(AtomicBool::new(false)));
        let capture = Arc::new(CaptureSink(Mutex::new(Vec::new())));

        let hda = IntelHda::new_with_sink(
            bus,
            &root,
            DEFAULT_ADDRESS,
            ram.clone(),
            clock.clone(),
            irq.clone(),
            None,
            capture.clone(),
        )
        .unwrap();
        let mmio = HdaMmio(Arc::clone(&hda.core));

        // 1. Bring controller out of reset (GCTL.CRST = 1) -> STATESTS bit 0 (Codec 0).
        mmio.write(0x08, &1u32.to_le_bytes());
        let mut statests = [0u8; 2];
        mmio.read(0x0E, &mut statests);
        assert_eq!(u16::from_le_bytes(statests), 0x0001);

        // 2. Configure CORB @ 0x1000 and RIRB @ 0x2000, enable interrupts, send GET_VENDOR_ID (NID 0).
        mmio.write(0x20, &(INTCTL_GIE | INTCTL_CIE | (1 << NUM_ISS)).to_le_bytes());
        mmio.write(0x40, &0x1000u32.to_le_bytes()); // CORBLBASE
        mmio.write(0x50, &0x2000u32.to_le_bytes()); // RIRBLBASE
        mmio.write(0x4C, &[0x02]); // CORBRUN
        mmio.write(0x5C, &[0x03]); // RIRBDMAEN | RINTCTL

        // Verb at CORB[1]: CAD=0, NID=0, verb=0xF00 (GET_PARAMETER), param=0x00 (VENDOR_ID).
        let verb = 0x000F_0000u32;
        ram.write(0x1004, &verb.to_le_bytes());
        mmio.write(0x48, &1u16.to_le_bytes()); // CORBWP = 1

        let mut rirb_entry = [0u8; 8];
        ram.read(0x2008, &mut rirb_entry);
        assert_eq!(u32::from_le_bytes(rirb_entry[0..4].try_into().unwrap()), 0x1AF4_0012);
        assert!(irq.0.load(Ordering::SeqCst));
        mmio.write(0x5D, &[0x01]); // clear RINTFL
        assert!(!irq.0.load(Ordering::SeqCst));

        // 3. Configure output stream 0 (index NUM_ISS = 4, offset 0x100) with a 1-entry BDL (IOC=1).
        let pcm_gpa = 0x4000u64;
        let sample_count = 960usize; // 480 stereo frames = 10 ms @ 48 kHz
        let mut pcm_bytes = Vec::with_capacity(sample_count * 2);
        for i in 0..sample_count {
            pcm_bytes.extend_from_slice(&((i as i16).wrapping_mul(17)).to_le_bytes());
        }
        ram.write(pcm_gpa, &pcm_bytes);

        let bdl_gpa = 0x3000u64;
        let mut bdl = [0u8; 16];
        bdl[0..8].copy_from_slice(&pcm_gpa.to_le_bytes());
        bdl[8..12].copy_from_slice(&(pcm_bytes.len() as u32).to_le_bytes());
        bdl[12..16].copy_from_slice(&1u32.to_le_bytes()); // IOC = 1
        ram.write(bdl_gpa, &bdl);

        let sd_off = SD_BASE + (NUM_ISS as u64) * SD_STRIDE;
        mmio.write(sd_off + 0x08, &(pcm_bytes.len() as u32).to_le_bytes()); // CBL
        mmio.write(sd_off + 0x0C, &0u16.to_le_bytes()); // LVI = 0 (1 entry)
        mmio.write(sd_off + 0x12, &0x0011u16.to_le_bytes()); // 48 kHz, 16-bit, stereo
        mmio.write(sd_off + 0x18, &(bdl_gpa as u32).to_le_bytes()); // BDPL
        mmio.write(sd_off, &((1u32 << 20) | SD_CTL_RUN | SD_CTL_IOCE).to_le_bytes()[..3]);

        hda.tick_for_test(Duration::from_millis(10));
        assert!(irq.0.load(Ordering::SeqCst), "BCIS interrupt should fire after completing IOC BDL entry");
        let captured = capture.0.lock().unwrap();
        assert!(captured.len() >= sample_count, "expected >= {sample_count} PCM samples, got {}", captured.len());
        assert_eq!(captured[1], 17);
        assert_eq!(captured[2], 34);
    }
}
