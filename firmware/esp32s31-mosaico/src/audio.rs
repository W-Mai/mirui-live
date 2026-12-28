//! Onboard ES8311 I2S audio codec + NS4150B Class-D speaker output for ESP-Mosaico (ESP32-S31).
//!
//! Hardware wiring verified against `esp-mosaico/esp-mosaico-bsp` (`esp_mosaico.h` + `audio.c`):
//! - Codec: Everest ES8311 on shared `I2C0` (7-bit address `0x19`)
//! - `I2S0` master Philips 16-bit stereo (`MCLK = 256 * Fs`):
//!   * `MCLK` = `GPIO54`
//!   * `BCLK` = `GPIO37`
//!   * `WS`   = `GPIO49`
//!   * `DOUT` = `GPIO52`
//! - `PA_CTRL` (NS4150B Class-D amp enable, active-high) = `GPIO45`
//!
//! The I2S peripheral, DMA stream buffer, and PA pin belong to the board so rebuilding a
//! `mirui-live` preview never reacquires pins, reallocates DMA memory, or pops the speaker.

use alloc::rc::Rc;
use core::cell::RefCell;

use esp_hal::{
    Blocking,
    delay::Delay,
    dma::DmaTxStreamBuf,
    gpio::{Level, Output, OutputConfig},
    i2c::master::I2c,
    i2s::master::{Channels, DataFormat, I2s, I2sTx, I2sTxDmaTransfer, TdmConfig},
    peripherals::{DMA_CH0, GPIO37, GPIO45, GPIO49, GPIO52, GPIO54, I2S0},
    time::Rate,
};
use mirui::{
    app::plugins::AudioPlugin,
    audio::{AudioBank, AudioCommand, AudioMixer, AudioOutputState, AudioSink, MixerError},
};

const ES8311_ADDR: u8 = 0x19;
const RATE: u32 = 16_000;
const DMA_BYTES: usize = 4096; // 64 ms of 16-bit stereo @ 16 kHz (survives route-mount spikes).
const DMA_CHUNK: usize = 1024;
static BANK: AudioBank = AudioBank::new(&[]);

pub type SharedI2c = Rc<RefCell<I2c<'static, Blocking>>>;

/// Map perceptual user volume (`0..=100`) onto ES8311 DAC register `0x32` (0.5 dB / LSB,
/// `0xBF` = 0.0 dB): `0` => `0x00` (soft-muted), `1%` => `0x79` (-35.0 dB),
/// `80%` (default) => `0xC0` (+0.5 dB, +6 dB over old `0xB4`), `100%` => `0xD2` (+9.5 dB).
#[inline]
pub const fn es8311_volume_reg(percent: u8) -> u8 {
    let clamped = if percent > 100 { 100 } else { percent };
    if clamped == 0 {
        0x00
    } else {
        (120u16 + (clamped as u16 * 90 + 50) / 100) as u8
    }
}

type Tx = I2sTx<'static, Blocking>;
type Stream = I2sTxDmaTransfer<'static, Blocking, DmaTxStreamBuf>;

enum Playback {
    Idle(Tx, DmaTxStreamBuf),
    Playing(Stream),
}

struct OutputState {
    i2c: SharedI2c,
    playback: Option<Playback>,
    pa_ctrl: Output<'static>,
    mixer: AudioMixer<8>,
    state: AudioOutputState,
    codec_id: u16,
    codec_ready: bool,
    volume: u8,
    muted: bool,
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
        pa_pin: GPIO45<'static>,
    ) -> Self {
        // Keep Class-D amplifier muted during I2S clock startup & ES8311 power-up to avoid pop.
        let mut pa_ctrl = Output::new(pa_pin, Level::Low, OutputConfig::default());

        let config = TdmConfig::new_tdm_philips()
            .with_sample_rate(Rate::from_hz(RATE))
            .with_channels(Channels::STEREO)
            .with_data_format(DataFormat::Data16Channel16);
        let i2s = I2s::new(i2s0, dma, config)
            .expect("I2S0 configuration")
            .with_mclk(mclk);
        let tx = i2s
            .i2s_tx
            .with_bclk(bclk)
            .with_ws(ws)
            .with_dout(dout)
            .build();

        let (codec_id, codec_ready) = {
            let mut bus = i2c.borrow_mut();
            init_es8311_dac_16k(&mut bus)
        };

        // Static internal DMA-capable SRAM ring buffer (never placed in PSRAM).
        let mut buffer = esp_hal::dma_tx_stream_buffer!(DMA_BYTES, DMA_CHUNK);
        buffer.push_with(|bytes| {
            bytes.fill(0);
            bytes.len()
        });
        let playback = if codec_ready {
            match tx.write(buffer) {
                Ok(stream) => {
                    pa_ctrl.set_high();
                    Playback::Playing(stream)
                }
                Err((_, tx, buffer)) => Playback::Idle(tx, buffer),
            }
        } else {
            Playback::Idle(tx, buffer)
        };

        Self(Rc::new(RefCell::new(OutputState {
            i2c,
            playback: Some(playback),
            pa_ctrl,
            mixer: AudioMixer::new(&BANK, RATE).expect("AudioMixer init"),
            state: AudioOutputState::Stopped,
            codec_id,
            codec_ready,
            volume: mirui_mosaico::DEFAULT_VOLUME,
            muted: false,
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

    pub fn plugin(&self) -> AudioPlugin<Self, 16> {
        AudioPlugin::with_capacity(self.clone(), &BANK)
    }

    /// Refill the I2S DMA stream buffer (called every main-loop iteration, even when UI is idle).
    pub fn pump(&self) {
        let mut out = self.0.borrow_mut();
        if !out.codec_ready || out.state != AudioOutputState::Ready {
            return;
        }
        let playback = out.playback.take().expect("I2S DMA ownership");
        out.playback = Some(out.refill(playback));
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

    fn refill(&mut self, playback: Playback) -> Playback {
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
        if self.mixer.active_voice_count() == 0 {
            bytes.fill(0);
            return bytes.len();
        }
        let mut samples = [0i16; 32];
        for block in bytes.chunks_mut(samples.len() * 4) {
            let count = block.len() / 4;
            let mono = &mut samples[..count];
            self.mixer.render_mono(mono);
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

    fn suspend(&mut self) {
        let mut out = self.0.borrow_mut();
        out.pa_ctrl.set_low();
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
        }
        Ok(())
    }

    fn stop(&mut self) {
        let mut out = self.0.borrow_mut();
        out.pa_ctrl.set_low();
        out.state = AudioOutputState::Stopped;
    }

    fn state(&self) -> AudioOutputState {
        self.0.borrow().state
    }
}

/// Configure ES8311 as a 16-bit Philips I2S DAC slave driven by `MCLK = 4.096 MHz` (`256 * 16 kHz`).
/// Sequence matches Espressif's `esp_codec_dev` (`es8311.c`) + `esp-mosaico-bsp` (`audio.c`).
fn init_es8311_dac_16k(i2c: &mut I2c<'static, Blocking>) -> (u16, bool) {
    let delay = Delay::new();
    let mut id_hi = [0u8; 1];
    let mut id_lo = [0u8; 1];
    let probed = i2c.write_read(ES8311_ADDR, &[0xFD], &mut id_hi).is_ok()
        && i2c.write_read(ES8311_ADDR, &[0xFE], &mut id_lo).is_ok();
    if !probed {
        return (0, false);
    }
    let chip_id = (u16::from(id_hi[0]) << 8) | u16::from(id_lo[0]);

    // Standard `es8311_open` + `es8311_set_fs(16k, 16-bit, MCLK=4.096MHz)` + `es8311_start(DAC)`.
    // Volume `0xB4` (~ -5.5 dB DAC + ~3.6 dB NS4150B 5V/3.3V PA gain) keeps speaker clean & punchy.
    const INIT_SEQ: &[(u8, u8)] = &[
        (0x0D, 0xFA), // System power-down baseline
        (0x44, 0x08), // Enhance I2C noise immunity (written twice per ES8311 errata)
        (0x44, 0x08),
        (0x01, 0x30), // Clock manager baseline
        (0x02, 0x00), // pre_div=1, pre_multi=1 (4.096 MHz MCLK @ 16 kHz)
        (0x03, 0x10), // fs_mode=0 (single-speed), adc_osr=0x10
        (0x16, 0x24), // ADC bias
        (0x04, 0x20), // dac_osr=0x20 (for 16 kHz @ 256x MCLK)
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
        (0x0A, 0x0C), // ADC SDP: Philips I2S (00), 16-bit (011)
        (0x13, 0x10), // Enable output driver to speaker amp
        (0x1B, 0x0A),
        (0x1C, 0x6A),
        (0x44, 0x08), // No internal DAC-to-ADC loopback ref (`ref_enable = false`)
        // `es8311_start` DAC power-up
        (0x17, 0xBF),
        (0x0E, 0x02), // Power up analog PGA/modulator
        (0x12, 0x00), // Power up DAC
        (0x14, 0x1A), // Analog mic config (DMIC off)
        (0x0D, 0x01), // Power up analog VMID/reference
        (0x15, 0x40),
        (0x37, 0x08), // Smooth DAC volume ramp
        (0x45, 0x00),
        (0x31, 0x00),                                             // Unmute DAC
        (0x32, es8311_volume_reg(mirui_mosaico::DEFAULT_VOLUME)), // Calibrated +0.5 dB speaker default
    ];

    for &(reg, val) in INIT_SEQ {
        if i2c.write(ES8311_ADDR, &[reg, val]).is_err() {
            return (chip_id, false);
        }
    }
    delay.delay_millis(10);
    (chip_id, true)
}
