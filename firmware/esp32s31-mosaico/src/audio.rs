//! Onboard ES8311 full-duplex I2S audio codec (speaker DAC + on-demand mic ADC)
//! and NS4150B Class-D amplifier for ESP-Mosaico (ESP32-S31).
//!
//! Hardware wiring verified against `esp-mosaico/esp-mosaico-bsp` (`esp_mosaico.h` + `audio.c`):
//! - Codec: Everest ES8311 on shared `I2C0` (7-bit address `0x19`)
//! - `I2S0` master Philips 16-bit stereo @ 24 kHz (`MCLK = 6.144 MHz = 256 * Fs`):
//!   * `MCLK`  = `GPIO54`
//!   * `BCLK`  = `GPIO37`
//!   * `WS`    = `GPIO49`
//!   * `SDOUT` = `GPIO52` (DAC speaker playback)
//!   * `DSIN`  = `GPIO40` (ADC mic input, full-duplex `signal_loopback` sharing BCLK/WS)
//! - `PA_CTRL` (NS4150B Class-D amp enable, active-high) = `GPIO45`
//!
//! Features:
//! - Zero-alloc QOA clip streaming via `AudioMixer` + lock-free 8-band output spectrum
//! - On-demand full-duplex I2S RX DMA (only active while `mic.listening || mic.recording`)
//! - Live 8-band microphone spectrum + bounded 4 s PSRAM PCM recording + pitch-shifted playback

use alloc::rc::Rc;
use alloc::vec::Vec;
use core::cell::RefCell;

use esp_hal::{
    Blocking,
    delay::Delay,
    dma::{DmaRxStreamBuf, DmaTxStreamBuf},
    gpio::{Level, Output, OutputConfig},
    i2c::master::I2c,
    i2s::master::{
        Channels, DataFormat, I2s, I2sRx, I2sRxDmaTransfer, I2sTx, I2sTxDmaTransfer, TdmConfig,
    },
    peripherals::{DMA_CH0, GPIO37, GPIO40, GPIO45, GPIO49, GPIO52, GPIO54, I2S0},
    time::Rate,
};
use mirui::{
    app::plugins::AudioPlugin,
    audio::{
        AudioBank, AudioClip, AudioCommand, AudioMixer, AudioOutputState, AudioSink, ClipId,
        MixerError, SPECTRUM_BANDS,
    },
    prelude::Fixed,
};
use mirui_mosaico::MicControl;

const ES8311_ADDR: u8 = 0x19;
const RATE: u32 = 24_000;
const TX_DMA_BYTES: usize = 4096; // ~43 ms of 16-bit stereo @ 24 kHz.
const TX_DMA_CHUNK: usize = 1024;
const RX_DMA_BYTES: usize = 2048; // ~21 ms of 16-bit stereo RX @ 24 kHz (drained every tick).
const RX_DMA_CHUNK: usize = 512;
/// Bounded PSRAM circular mic recording capacity: 4 seconds @ 24 kHz mono (~192 KiB in 8 MiB PSRAM).
const MAX_MIC_RECORD_SAMPLES: usize = RATE as usize * 4;
static BANK: AudioBank = AudioBank::new(&[]);

pub type SharedI2c = Rc<RefCell<I2c<'static, Blocking>>>;

/// Map perceptual user volume (`0..=100`) onto ES8311 DAC register `0x32` (0.5 dB / LSB,
/// `0xBF` = 0.0 dB): `0` => `0x00` (soft-muted), `1%` => `0x79` (-35.0 dB),
/// `80%` (default) => `0xC0` (+0.5 dB), `100%` => `0xD2` (+9.5 dB).
#[inline]
pub const fn es8311_volume_reg(percent: u8) -> u8 {
    let clamped = if percent > 100 { 100 } else { percent };
    if clamped == 0 {
        0x00
    } else {
        (120u16 + (clamped as u16 * 90 + 50) / 100) as u8
    }
}

/// Snapshot of live microphone telemetry read back into `MosaicoTelemetry`.
#[derive(Clone, Copy, Debug, Default)]
pub struct MicSnapshot {
    pub level: u8,
    pub spectrum_packed: u64,
    pub recorded_ms: u32,
}

/// Zero-alloc, zero-float 8-band octave analyzer for live microphone input.
struct MicSpectrum {
    lp: [i32; SPECTRUM_BANDS],
    acc: [u32; SPECTRUM_BANDS],
    smoothed: [u8; SPECTRUM_BANDS],
    peak_acc: u32,
    level: u8,
    block_samples: u16,
    block_size: u16,
    packed: u64,
}

impl MicSpectrum {
    const fn new(sample_rate: u32) -> Self {
        let block = (sample_rate / 40) as u16; // ~25 ms block (~600 samples @ 24 kHz)
        Self {
            lp: [0; SPECTRUM_BANDS],
            acc: [0; SPECTRUM_BANDS],
            smoothed: [0; SPECTRUM_BANDS],
            peak_acc: 0,
            level: 0,
            block_samples: 0,
            block_size: block,
            packed: 0,
        }
    }

    fn reset(&mut self) {
        self.lp = [0; SPECTRUM_BANDS];
        self.acc = [0; SPECTRUM_BANDS];
        self.smoothed = [0; SPECTRUM_BANDS];
        self.peak_acc = 0;
        self.level = 0;
        self.block_samples = 0;
        self.packed = 0;
    }

    #[inline]
    fn push(&mut self, sample: i16) {
        let x = i32::from(sample);
        let mag = x.unsigned_abs();
        if mag > self.peak_acc {
            self.peak_acc = mag;
        }
        let mut prev_lp = 0i32;
        for band in 0..SPECTRUM_BANDS {
            let shift = (SPECTRUM_BANDS - band) as u32;
            let state = self.lp[band];
            let next = state + ((x - state) >> shift);
            self.lp[band] = next;
            let val = if band == 0 {
                next.unsigned_abs()
            } else {
                (next - prev_lp).unsigned_abs()
            };
            if val > self.acc[band] {
                self.acc[band] = val;
            }
            prev_lp = next;
        }
        self.block_samples += 1;
        if self.block_samples >= self.block_size {
            self.block_samples = 0;
            for band in 0..SPECTRUM_BANDS {
                let gain = 2 + (band as u32 / 2);
                let raw = ((self.acc[band].saturating_mul(gain)) >> 6).min(255) as u8;
                let prev = self.smoothed[band];
                self.smoothed[band] = if raw >= prev {
                    raw
                } else {
                    prev.saturating_sub(((prev - raw) >> 2).max(5))
                };
                self.acc[band] = 0;
            }
            let raw_lvl = (self.peak_acc >> 6).min(255) as u8;
            self.level = if raw_lvl >= self.level {
                raw_lvl
            } else {
                self.level
                    .saturating_sub(((self.level - raw_lvl) >> 2).max(5))
            };
            self.peak_acc = 0;
            self.packed = u64::from_le_bytes(self.smoothed);
        }
    }
}

/// Linear-interpolating fixed-point playback cursor for PSRAM microphone recordings.
struct MicPlayback {
    active: bool,
    idx: usize,
    phase_fp: u32,
    step_fp: u32,
}

impl MicPlayback {
    const fn idle() -> Self {
        Self {
            active: false,
            idx: 0,
            phase_fp: 0,
            step_fp: 1 << 16,
        }
    }

    fn start(&mut self, rate: Fixed, len: usize) {
        if len == 0 {
            self.active = false;
            return;
        }
        // `Fixed` is Q16.16, so `rate.to_bits()` is directly the Q16.16 step per output sample!
        let step = (rate
            .clamp(Fixed::from_ratio(1, 4), Fixed::from_int(4))
            .to_bits() as u32)
            .max(1 << 14);
        self.idx = 0;
        self.phase_fp = 0;
        self.step_fp = step;
        self.active = true;
    }

    #[inline]
    fn next_sample(&mut self, pcm: &[i16]) -> Option<i16> {
        if !self.active || self.idx >= pcm.len() {
            self.active = false;
            return None;
        }
        let a = i32::from(pcm[self.idx]);
        let b = if self.idx + 1 < pcm.len() {
            i32::from(pcm[self.idx + 1])
        } else {
            a
        };
        let frac = (self.phase_fp & 0xFFFF) as i32;
        let out =
            (a + (((b - a) * frac) >> 16)).clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;

        self.phase_fp = self.phase_fp.saturating_add(self.step_fp);
        let adv = (self.phase_fp >> 16) as usize;
        self.phase_fp &= 0xFFFF;
        self.idx = self.idx.saturating_add(adv);
        if self.idx >= pcm.len() {
            self.active = false;
        }
        Some(out)
    }
}

type Tx = I2sTx<'static, Blocking>;
type TxStream = I2sTxDmaTransfer<'static, Blocking, DmaTxStreamBuf>;
type Rx = I2sRx<'static, Blocking>;
type RxStream = I2sRxDmaTransfer<'static, Blocking, DmaRxStreamBuf>;

enum Playback {
    Idle(Tx, DmaTxStreamBuf),
    Playing(TxStream),
}

enum MicRx {
    Idle(Rx, DmaRxStreamBuf),
    Active(RxStream),
}

struct OutputState {
    i2c: SharedI2c,
    playback: Option<Playback>,
    mic_rx: Option<MicRx>,
    pa_ctrl: Output<'static>,
    mixer: AudioMixer<8>,
    state: AudioOutputState,
    codec_id: u16,
    codec_ready: bool,
    volume: u8,
    muted: bool,

    mic_ctl: MicControl,
    mic_spectrum: MicSpectrum,
    mic_pcm: Vec<i16>,
    mic_play: MicPlayback,
}

#[derive(Clone)]
pub struct Speaker(Rc<RefCell<OutputState>>);

impl Speaker {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        i2c: SharedI2c,
        i2s0: I2S0<'static>,
        dma: DMA_CH0<'static>,
        mclk: GPIO54<'static>,
        bclk: GPIO37<'static>,
        ws: GPIO49<'static>,
        dout: GPIO52<'static>,
        din: GPIO40<'static>,
        pa_pin: GPIO45<'static>,
    ) -> Self {
        // Keep Class-D amplifier muted during I2S clock startup & ES8311 power-up to avoid pop.
        let mut pa_ctrl = Output::new(pa_pin, Level::Low, OutputConfig::default());

        let config = TdmConfig::new_tdm_philips()
            .with_sample_rate(Rate::from_hz(RATE))
            .with_channels(Channels::STEREO)
            .with_data_format(DataFormat::Data16Channel16)
            .with_signal_loopback(true);
        let i2s = I2s::new(i2s0, dma, config)
            .expect("I2S0 configuration")
            .with_mclk(mclk);
        let tx = i2s
            .i2s_tx
            .with_bclk(bclk)
            .with_ws(ws)
            .with_dout(dout)
            .build();
        let rx = i2s.i2s_rx.with_din(din).build();

        let (codec_id, codec_ready) = {
            let mut bus = i2c.borrow_mut();
            init_es8311_24k(&mut bus)
        };

        // Static internal DMA-capable SRAM ring buffers (never placed in PSRAM).
        let mut tx_buffer = esp_hal::dma_tx_stream_buffer!(TX_DMA_BYTES, TX_DMA_CHUNK);
        tx_buffer.push_with(|bytes| {
            bytes.fill(0);
            bytes.len()
        });
        let rx_buffer = esp_hal::dma_rx_stream_buffer!(RX_DMA_BYTES, RX_DMA_CHUNK);

        let playback = if codec_ready {
            match tx.write(tx_buffer) {
                Ok(stream) => {
                    pa_ctrl.set_high();
                    Playback::Playing(stream)
                }
                Err((_, tx, buffer)) => Playback::Idle(tx, buffer),
            }
        } else {
            Playback::Idle(tx, tx_buffer)
        };

        Self(Rc::new(RefCell::new(OutputState {
            i2c,
            playback: Some(playback),
            mic_rx: Some(MicRx::Idle(rx, rx_buffer)),
            pa_ctrl,
            mixer: AudioMixer::new(&BANK, RATE).expect("AudioMixer init"),
            state: AudioOutputState::Stopped,
            codec_id,
            codec_ready,
            volume: mirui_mosaico::DEFAULT_VOLUME,
            muted: false,
            mic_ctl: MicControl {
                play_rate: Fixed::ONE,
                ..MicControl::default()
            },
            mic_spectrum: MicSpectrum::new(RATE),
            mic_pcm: Vec::new(),
            mic_play: MicPlayback::idle(),
        })))
    }

    pub fn codec_id(&self) -> u16 {
        self.0.borrow().codec_id
    }

    pub fn is_ready(&self) -> bool {
        self.0.borrow().codec_ready
    }

    /// Dynamically adjust ES8311 hardware DAC volume (`0..=100`) with pop-free hardware ramp.
    pub fn set_volume(&self, percent: u8) {
        let clamped = percent.min(100);
        let mut out = self.0.borrow_mut();
        if out.volume == clamped {
            return;
        }
        out.volume = clamped;
        out.sync_codec_gain();
    }

    /// Dynamically mute/unmute ES8311 DAC (`0x31`) and NS4150B Class-D speaker amp (`PA_CTRL`).
    pub fn set_muted(&self, muted: bool) {
        let mut out = self.0.borrow_mut();
        if out.muted == muted {
            return;
        }
        out.muted = muted;
        out.sync_codec_gain();
    }

    /// Apply microphone listening/recording/clear/playback requests from `MosaicoMic`.
    pub fn sync_mic(&self, ctl: MicControl) {
        let mut out = self.0.borrow_mut();
        let prev = out.mic_ctl;
        out.mic_ctl = ctl;

        if ctl.clear_seq != prev.clear_seq {
            out.mic_play.active = false;
            out.mic_pcm.clear();
        }
        if ctl.recording && !prev.recording {
            out.mic_play.active = false;
            out.mic_pcm.clear();
            if out.mic_pcm.capacity() < MAX_MIC_RECORD_SAMPLES {
                let _ = out.mic_pcm.try_reserve(MAX_MIC_RECORD_SAMPLES);
            }
        }
        if ctl.play_seq != prev.play_seq && !out.mic_pcm.is_empty() {
            let len = out.mic_pcm.len();
            out.mic_play.start(ctl.play_rate, len);
        }

        let want_rx = out.codec_ready && (ctl.listening || ctl.recording);
        if !want_rx {
            out.stop_mic_rx();
            out.mic_spectrum.reset();
        } else {
            out.start_mic_rx();
        }
    }

    /// Latest microphone spectrum & recording duration snapshot for `MosaicoTelemetry`.
    pub fn mic_snapshot(&self) -> MicSnapshot {
        let out = self.0.borrow();
        let recorded_ms = ((out.mic_pcm.len() as u64 * 1000) / u64::from(RATE)) as u32;
        MicSnapshot {
            level: out.mic_spectrum.level,
            spectrum_packed: out.mic_spectrum.packed,
            recorded_ms,
        }
    }

    pub fn plugin(&self) -> AudioPlugin<Self, 16> {
        AudioPlugin::with_capacity(self.clone(), &BANK)
    }

    /// Refill the I2S TX DMA stream and drain on-demand I2S RX mic DMA (called every loop tick).
    pub fn pump(&self) {
        let mut out = self.0.borrow_mut();
        if !out.codec_ready {
            return;
        }
        if out.state == AudioOutputState::Ready {
            let playback = out.playback.take().expect("I2S TX DMA ownership");
            out.playback = Some(out.refill_tx(playback));
        }
        if out.mic_ctl.listening || out.mic_ctl.recording {
            out.pump_mic_rx();
        }
    }
}

impl OutputState {
    fn is_output_audible(&self) -> bool {
        self.codec_ready && self.state == AudioOutputState::Ready && !self.muted && self.volume > 0
    }

    fn sync_codec_gain(&mut self) {
        if !self.codec_ready {
            return;
        }
        let reg = es8311_volume_reg(self.volume);
        let soft_mute = if self.muted || self.volume == 0 {
            0x60u8
        } else {
            0x00u8
        };
        {
            let mut bus = self.i2c.borrow_mut();
            let _ = bus.write(ES8311_ADDR, &[0x32, reg]);
            let _ = bus.write(ES8311_ADDR, &[0x31, soft_mute]);
        }
        if self.is_output_audible() {
            self.pa_ctrl.set_high();
        } else {
            self.pa_ctrl.set_low();
        }
    }

    fn start_mic_rx(&mut self) {
        let rx_state = self.mic_rx.take().expect("I2S RX ownership");
        self.mic_rx = Some(match rx_state {
            MicRx::Active(stream) => MicRx::Active(stream),
            MicRx::Idle(rx, buf) => match rx.read(buf) {
                Ok(stream) => MicRx::Active(stream),
                Err((_, rx, buf)) => MicRx::Idle(rx, buf),
            },
        });
    }

    fn stop_mic_rx(&mut self) {
        let rx_state = self.mic_rx.take().expect("I2S RX ownership");
        self.mic_rx = Some(match rx_state {
            MicRx::Idle(rx, buf) => MicRx::Idle(rx, buf),
            MicRx::Active(stream) => {
                let (rx, buf) = stream.stop();
                MicRx::Idle(rx, buf)
            }
        });
    }

    fn pump_mic_rx(&mut self) {
        let mut rx_state = self.mic_rx.take().expect("I2S RX ownership");
        let mut scratch = [0u8; 512];
        if let MicRx::Active(ref mut stream) = rx_state {
            for _ in 0..8 {
                let n = stream.pop(&mut scratch);
                if n < 4 {
                    break;
                }
                for frame in scratch[..n].as_chunks::<4>().0 {
                    // Left channel 16-bit LE mono sample from ES8311 ADC.
                    let sample = i16::from_le_bytes([frame[0], frame[1]]);
                    self.mic_spectrum.push(sample);
                    if self.mic_ctl.recording && self.mic_pcm.len() < MAX_MIC_RECORD_SAMPLES {
                        self.mic_pcm.push(sample);
                    }
                }
            }
            if stream.is_done()
                && let MicRx::Active(s) = rx_state
            {
                let (_, rx, buf) = s.wait();
                rx_state = match rx.read(buf) {
                    Ok(stream) => MicRx::Active(stream),
                    Err((_, rx, buf)) => MicRx::Idle(rx, buf),
                };
            }
        }
        self.mic_rx = Some(rx_state);
    }

    fn refill_tx(&mut self, playback: Playback) -> Playback {
        let (tx, mut buffer) = match playback {
            Playback::Idle(tx, buffer) => (tx, buffer),
            Playback::Playing(mut stream) if !stream.is_done() => {
                // Keep BCLK/WS/zero-PCM continuous so ES8311 never clicks or clips on short tones.
                stream.push_with(|bytes| self.fill(bytes));
                return Playback::Playing(stream);
            }
            Playback::Playing(stream) => {
                let (result, tx, buffer) = stream.wait();
                if result.is_err() {
                    self.state = AudioOutputState::Failed;
                    self.pa_ctrl.set_low();
                    return Playback::Idle(tx, buffer);
                }
                (tx, buffer)
            }
        };
        buffer.push_with(|bytes| self.fill(bytes));
        match tx.write(buffer) {
            Ok(stream) => {
                if self.is_output_audible() {
                    self.pa_ctrl.set_high();
                } else {
                    self.pa_ctrl.set_low();
                }
                Playback::Playing(stream)
            }
            Err((_, tx, buffer)) => {
                self.state = AudioOutputState::Failed;
                self.pa_ctrl.set_low();
                Playback::Idle(tx, buffer)
            }
        }
    }

    fn fill(&mut self, bytes: &mut [u8]) -> usize {
        if self.mixer.active_voice_count() == 0
            && self.mixer.spectrum_packed() == 0
            && !self.mic_play.active
        {
            bytes.fill(0);
            return bytes.len();
        }
        let mut samples = [0i16; 32];
        for block in bytes.chunks_mut(samples.len() * 4) {
            let count = block.len() / 4;
            let mono = &mut samples[..count];
            self.mixer.render_mono(mono);
            if self.mic_play.active {
                for s in mono.iter_mut() {
                    if let Some(m) = self.mic_play.next_sample(&self.mic_pcm) {
                        *s = s.saturating_add(m);
                    } else {
                        break;
                    }
                }
            }
            for (frame, sample) in block.as_chunks_mut::<4>().0.iter_mut().zip(mono) {
                let [lo, hi] = sample.to_le_bytes();
                *frame = [lo, hi, lo, hi];
            }
        }
        bytes.len()
    }
}

impl AudioSink for Speaker {
    type Error = MixerError;

    fn start(&mut self, bank: &'static AudioBank) -> Result<(), Self::Error> {
        let mut out = self.0.borrow_mut();
        out.mixer = AudioMixer::new(bank, RATE)?;
        out.state = if out.codec_ready {
            AudioOutputState::Ready
        } else {
            AudioOutputState::Failed
        };
        if out.is_output_audible() {
            out.pa_ctrl.set_high();
        } else {
            out.pa_ctrl.set_low();
        }
        Ok(())
    }

    fn submit(&mut self, command: AudioCommand) -> Result<(), Self::Error> {
        let mut out = self.0.borrow_mut();
        out.mixer.apply(command)
    }

    fn load_clip(&mut self, id: ClipId, clip: AudioClip) -> Result<(), Self::Error> {
        self.0.borrow_mut().mixer.load_clip(id, clip);
        Ok(())
    }

    fn unload_clip(&mut self, id: ClipId) -> Result<(), Self::Error> {
        self.0.borrow_mut().mixer.unload_clip(id);
        Ok(())
    }

    fn spectrum_packed(&self) -> u64 {
        self.0.borrow().mixer.spectrum_packed()
    }

    fn suspend(&mut self) {
        let mut out = self.0.borrow_mut();
        out.pa_ctrl.set_low();
        out.stop_mic_rx();
        out.state = AudioOutputState::Suspended;
    }

    fn resume(&mut self) -> Result<(), Self::Error> {
        let mut out = self.0.borrow_mut();
        if out.codec_ready {
            out.state = AudioOutputState::Ready;
            if out.is_output_audible() {
                out.pa_ctrl.set_high();
            } else {
                out.pa_ctrl.set_low();
            }
            if out.mic_ctl.listening || out.mic_ctl.recording {
                out.start_mic_rx();
            }
        }
        Ok(())
    }

    fn stop(&mut self) {
        let mut out = self.0.borrow_mut();
        out.pa_ctrl.set_low();
        out.stop_mic_rx();
        out.state = AudioOutputState::Stopped;
    }

    fn state(&self) -> AudioOutputState {
        self.0.borrow().state
    }
}

/// Configure ES8311 as a 16-bit full-duplex Philips I2S DAC + ADC slave driven by
/// `MCLK = 6.144 MHz` (`256 * 24 kHz`), matching Espressif's `es8311.c` `coeff_div` table.
fn init_es8311_24k(i2c: &mut I2c<'static, Blocking>) -> (u16, bool) {
    let delay = Delay::new();
    let mut id_hi = [0u8; 1];
    let mut id_lo = [0u8; 1];
    let probed = i2c.write_read(ES8311_ADDR, &[0xFD], &mut id_hi).is_ok()
        && i2c.write_read(ES8311_ADDR, &[0xFE], &mut id_lo).is_ok();
    if !probed {
        return (0, false);
    }
    let chip_id = (u16::from(id_hi[0]) << 8) | u16::from(id_lo[0]);

    const INIT_SEQ: &[(u8, u8)] = &[
        (0x0D, 0xFA), // System power-down baseline
        (0x44, 0x08), // Enhance I2C noise immunity (written twice per ES8311 errata)
        (0x44, 0x08),
        (0x01, 0x30), // Clock manager baseline
        (0x02, 0x00), // pre_div=1, pre_multi=1 (6.144 MHz MCLK @ 24 kHz)
        (0x03, 0x10), // fs_mode=0 (single-speed), adc_osr=0x10
        (0x16, 0x24), // ADC scale/bias
        (0x04, 0x10), // dac_osr=0x10 (for 24 kHz @ 256x MCLK)
        (0x05, 0x00), // adc_div=1, dac_div=1
        (0x0B, 0x00), // System power-up ramp
        (0x0C, 0x00),
        (0x10, 0x1F), // Analog VMID bias
        (0x11, 0x7F),
        (0x00, 0x80), // CSM_ON=1, Slave mode (bit 6 = 0)
        (0x01, 0x3F), // Use MCLK pin, enable all internal codec clocks
        (0x06, 0x03), // BCLK non-inverted, bclk_div=4 (reg=3)
        (0x07, 0x00), // LRCK divider = 256 (0x00FF)
        (0x08, 0xFF),
        (0x09, 0x0C), // DAC SDP: Philips I2S (00), 16-bit (011), unmuted
        (0x0A, 0x0C), // ADC SDP: Philips I2S (00), 16-bit (011), unmuted
        (0x13, 0x10), // Enable output driver to speaker amp
        (0x1B, 0x0A),
        (0x1C, 0x6A),
        (0x44, 0x08), // No internal DAC-to-ADC loopback ref
        // Full-duplex DAC + analog mic ADC power-up
        (0x17, 0xBF), // ADC digital volume 0.0 dB
        (0x0E, 0x02), // Power up analog PGA & ADC modulator
        (0x12, 0x00), // Power up DAC
        (0x14, 0x1A), // Analog MIC1P/1N input, PGA gain +18 dB (DMIC off)
        (0x0D, 0x01), // Power up analog VMID/reference
        (0x15, 0x40),
        (0x37, 0x08), // Smooth DAC volume ramp
        (0x45, 0x00),
        (0x31, 0x00),                                             // Unmute DAC
        (0x32, es8311_volume_reg(mirui_mosaico::DEFAULT_VOLUME)), // Calibrated +0.5 dB default
    ];

    for &(reg, val) in INIT_SEQ {
        if i2c.write(ES8311_ADDR, &[reg, val]).is_err() {
            return (chip_id, false);
        }
    }
    delay.delay_millis(10);
    (chip_id, true)
}
