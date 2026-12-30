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
//! Real-time architecture:
//! - Both I2S TX (speaker) and on-demand I2S RX (microphone) are serviced by a preemptive
//!   `Priority2` interrupt task (`FROM_CPU_INTR3`) driven directly by GDMA `Eof` interrupts
//!   (~5.33 ms cadence, 6 x 512 B = 32 ms TX ring, 8 x 512 B = 42.6 ms RX ring).
//! - Core 0 UI layout/rendering or SPI NAND writes NEVER starve audio TX or drop mic RX frames,
//!   eliminating playback clicks ("underruns") and recording splices ("overruns").
//! - Transient DMA errors recover seamlessly without locking `AudioOutputState::Failed`.

use alloc::boxed::Box;
use alloc::rc::Rc;
use alloc::vec::Vec;
use core::cell::RefCell;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use critical_section::Mutex;
use embassy_futures::select::{Either, select};
use embassy_sync::{blocking_mutex::raw::CriticalSectionRawMutex, signal::Signal};
use embassy_time::{Duration, Timer};
use esp_hal::{
    Async, Blocking,
    delay::Delay,
    dma::{DmaRxStreamBuf, DmaTxStreamBuf},
    gpio::{Level, Output, OutputConfig},
    i2c::master::I2c,
    i2s::master::{
        Channels, DataFormat, I2s, I2sRx, I2sRxDmaTransfer, I2sTx, I2sTxDmaTransfer, TdmConfig,
    },
    interrupt::Priority,
    peripherals::{DMA_CH0, FROM_CPU_INTR3, GPIO37, GPIO40, GPIO45, GPIO49, GPIO52, GPIO54, I2S0},
    time::Rate,
};
use esp_rtos::embassy::InterruptExecutor;
use mirui::{
    app::plugins::AudioPlugin,
    audio::{
        AudioBank, AudioClip, AudioCommand, AudioMixer, AudioOutputState, AudioSink, ClipId,
        MixerError,
    },
    prelude::Fixed,
};
use mirui_live_esp32s31_mosaico::pure::{
    MicPlayback, MicSpectrum, MicSyncState, es8311_volume_reg, plan_mic_sync,
};
use mirui_mosaico::MicControl;
use static_cell::StaticCell;

use crate::board::now_ms;

const ES8311_ADDR: u8 = 0x19;
const RATE: u32 = 24_000;
/// 6 x 512 B = 3072 B (~32 ms of 16-bit stereo @ 24 kHz; 5.33 ms GDMA EOF cadence).
const TX_DMA_BYTES: usize = 3072;
const TX_DMA_CHUNK: usize = 512;
/// 8 x 512 B = 4096 B (~42.6 ms of 16-bit stereo RX @ 24 kHz; drained every <= 5.33 ms).
const RX_DMA_BYTES: usize = 4096;
const RX_DMA_CHUNK: usize = 512;
/// Bounded PSRAM circular mic recording capacity: 4 seconds @ 24 kHz mono (~192 KiB in PSRAM).
const MAX_MIC_RECORD_SAMPLES: usize = RATE as usize * 4;
const CMD_QUEUE_CAP: usize = 32;
const CLIP_QUEUE_CAP: usize = mirui::audio::MAX_AUDIO_CLIPS * 2;
static BANK: AudioBank = AudioBank::new(&[]);

pub type SharedI2c = Rc<RefCell<I2c<'static, Blocking>>>;

/// Diagnostic counters exposed to `[PERF]` logs to verify zero DMA underruns/overruns on silicon.
pub static AUDIO_TX_RESTARTS: AtomicU32 = AtomicU32::new(0);
pub static AUDIO_RX_RESTARTS: AtomicU32 = AtomicU32::new(0);

static AUDIO_OUTPUT_READY: AtomicBool = AtomicBool::new(false);
static AUDIO_WAKE: Signal<CriticalSectionRawMutex, ()> = Signal::new();

/// Narrow non-generic wrapper for transferring an owned [`AudioClip`] from Core 0 `main`
/// (`AudioSink::load_clip`) into Core 0's `FROM_CPU_INTR3` (`Priority2`) `audio_dma_task`.
///
/// SAFETY invariant:
/// 1. On `no_std`, `AudioClip` contains `alloc::rc::Rc<[u8]>` (`mirui/src/audio/clip.rs`).
///    `mirui::audio::clip::ClipRegistry::register` + `drain_ops` moves each freshly built
///    `AudioClip` by value into `AudioSink::load_clip` without retaining any clone, so
///    Core 0 `main` holds zero remaining `Rc` references after transfer (`strong_count == 1`).
/// 2. Both producer (`main`) and consumer (`FROM_CPU_INTR3`) execute strictly on Core 0 and
///    only access `AUDIO_MAILBOX` under `critical_section::with`; Core 1 never touches this
///    module or any `AudioClip`.
/// 3. All `AudioClip` drops occur either inside `audio_dma_task` or on Core 0 `main` outside
///    `critical_section::with`, never concurrently on two refcount holders.
struct UniqueAudioClip(AudioClip);
unsafe impl Send for UniqueAudioClip {}

enum ClipOp {
    Load(ClipId, UniqueAudioClip),
    Unload(ClipId),
}

struct AudioMailbox {
    cmd_buf: [Option<AudioCommand>; CMD_QUEUE_CAP],
    cmd_head: usize,
    cmd_tail: usize,
    cmd_len: usize,

    clip_ops: [Option<ClipOp>; CLIP_QUEUE_CAP],
    clip_len: usize,

    pending_bank: Option<&'static AudioBank>,

    mic_ctl: MicControl,
    mic_reset_seq: u32,

    // Telemetry published by `audio_dma_task` for lock-free reads from Core 0.
    mixer_spectrum_packed: u64,
    mic_level: u8,
    mic_spectrum_packed: u64,
    mic_recorded_ms: u32,
}

impl AudioMailbox {
    const fn new() -> Self {
        Self {
            cmd_buf: [None; CMD_QUEUE_CAP],
            cmd_head: 0,
            cmd_tail: 0,
            cmd_len: 0,
            clip_ops: [const { None }; CLIP_QUEUE_CAP],
            clip_len: 0,
            pending_bank: None,
            mic_ctl: MicControl {
                listening: false,
                recording: false,
                clear_seq: 0,
                play_seq: 0,
                play_rate: Fixed::ONE,
            },
            mic_reset_seq: 0,
            mixer_spectrum_packed: 0,
            mic_level: 0,
            mic_spectrum_packed: 0,
            mic_recorded_ms: 0,
        }
    }

    fn push_cmd(&mut self, cmd: AudioCommand) {
        if self.cmd_len == CMD_QUEUE_CAP {
            // Drop oldest command on burst overflow rather than stalling Core 0.
            self.cmd_tail = (self.cmd_tail + 1) % CMD_QUEUE_CAP;
            self.cmd_len -= 1;
        }
        self.cmd_buf[self.cmd_head] = Some(cmd);
        self.cmd_head = (self.cmd_head + 1) % CMD_QUEUE_CAP;
        self.cmd_len += 1;
    }

    fn pop_cmd(&mut self) -> Option<AudioCommand> {
        if self.cmd_len == 0 {
            return None;
        }
        let cmd = self.cmd_buf[self.cmd_tail].take();
        self.cmd_tail = (self.cmd_tail + 1) % CMD_QUEUE_CAP;
        self.cmd_len -= 1;
        cmd
    }

    fn push_clip_op(&mut self, op: ClipOp) -> Result<(), ClipOp> {
        if self.clip_len >= CLIP_QUEUE_CAP {
            return Err(op);
        }
        self.clip_ops[self.clip_len] = Some(op);
        self.clip_len += 1;
        Ok(())
    }
}

static AUDIO_MAILBOX: Mutex<RefCell<AudioMailbox>> = Mutex::new(RefCell::new(AudioMailbox::new()));

/// Snapshot of live microphone telemetry read back into `MosaicoTelemetry`.
#[derive(Clone, Copy, Debug, Default)]
pub struct MicSnapshot {
    pub level: u8,
    pub spectrum_packed: u64,
    pub recorded_ms: u32,
}

type Tx = I2sTx<'static, Async>;
type TxStream = I2sTxDmaTransfer<'static, Async, DmaTxStreamBuf>;
type Rx = I2sRx<'static, Async>;
type RxStream = I2sRxDmaTransfer<'static, Async, DmaRxStreamBuf>;

enum Playback {
    Idle(Tx, DmaTxStreamBuf),
    Playing(TxStream),
}

enum MicRx {
    Idle(Rx, DmaRxStreamBuf),
    Active(RxStream),
}

struct AudioEngine {
    mixer: AudioMixer<8>,
    mic_ctl: MicControl,
    mic_reset_seq: u32,
    mic_spectrum: MicSpectrum,
    mic_pcm: Vec<i16>,
    mic_play: MicPlayback,
}

impl AudioEngine {
    fn new(mic_pcm: Vec<i16>) -> Self {
        Self {
            mixer: AudioMixer::new(&BANK, RATE).expect("AudioMixer init"),
            mic_ctl: MicControl {
                play_rate: Fixed::ONE,
                ..MicControl::default()
            },
            mic_reset_seq: 0,
            mic_spectrum: MicSpectrum::new(RATE),
            mic_pcm,
            mic_play: MicPlayback::idle(),
        }
    }

    fn fill(&mut self, bytes: &mut [u8], output_ready: bool) -> usize {
        let aligned = bytes.len() & !3;
        let dst = &mut bytes[..aligned];
        if !output_ready
            || (self.mixer.active_voice_count() == 0
                && self.mixer.spectrum_packed() == 0
                && !self.mic_play.active)
        {
            dst.fill(0);
            return aligned;
        }
        let mut samples = [0i16; 32];
        for block in dst.chunks_mut(samples.len() * 4) {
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
        aligned
    }
}

struct ControlState {
    i2c: SharedI2c,
    pa_ctrl: Output<'static>,
    state: AudioOutputState,
    codec_id: u16,
    codec_ready: bool,
    volume: u8,
    muted: bool,
}

#[derive(Clone)]
pub struct Speaker(Rc<RefCell<ControlState>>);

impl Speaker {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        swi: FROM_CPU_INTR3<'static>,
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
        let pa_ctrl = Output::new(pa_pin, Level::Low, OutputConfig::default());

        let config = TdmConfig::new_tdm_philips()
            .with_sample_rate(Rate::from_hz(RATE))
            .with_channels(Channels::STEREO)
            .with_data_format(DataFormat::Data16Channel16)
            .with_signal_loopback(true);
        let i2s = I2s::new(i2s0, dma, config)
            .expect("I2S0 configuration")
            .with_mclk(mclk);

        let (codec_id, codec_ready) = {
            let mut bus = i2c.borrow_mut();
            init_es8311_24k(&mut bus)
        };

        // Pre-allocate the 4-second mic recording buffer once in 8 MiB PSRAM on Core 0 so the
        // preemptive Priority2 audio task performs ZERO heap allocations while recording/playing.
        let mut mic_pcm = Vec::new();
        let _ = mic_pcm.try_reserve_exact(MAX_MIC_RECORD_SAMPLES);

        if codec_ready {
            static EXECUTOR: StaticCell<InterruptExecutor<3>> = StaticCell::new();
            let executor = EXECUTOR.init(InterruptExecutor::new(swi));
            let spawner = executor.start(Priority::Priority2);
            spawner.spawn(
                audio_dma_task(i2s, bclk, ws, dout, din, mic_pcm).expect("audio_dma_task spawn"),
            );
        }

        Self(Rc::new(RefCell::new(ControlState {
            i2c,
            pa_ctrl,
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

    /// Reset microphone RX, spectrum, playback, and PSRAM recording buffer on module hot-reload.
    pub fn reset_mic(&self) {
        critical_section::with(|cs| {
            let mut mb = AUDIO_MAILBOX.borrow(cs).borrow_mut();
            mb.mic_reset_seq = mb.mic_reset_seq.wrapping_add(1);
            mb.mic_ctl = MicControl {
                play_rate: Fixed::ONE,
                ..MicControl::default()
            };
            mb.mic_level = 0;
            mb.mic_spectrum_packed = 0;
            mb.mic_recorded_ms = 0;
        });
        AUDIO_WAKE.signal(());
    }

    /// Apply microphone listening/recording/clear/playback requests from `MosaicoMic`.
    pub fn sync_mic(&self, ctl: MicControl) {
        critical_section::with(|cs| {
            AUDIO_MAILBOX.borrow(cs).borrow_mut().mic_ctl = ctl;
        });
        AUDIO_WAKE.signal(());
    }

    /// Latest microphone spectrum & recording duration snapshot for `MosaicoTelemetry`.
    pub fn mic_snapshot(&self) -> MicSnapshot {
        critical_section::with(|cs| {
            let mb = AUDIO_MAILBOX.borrow(cs).borrow();
            MicSnapshot {
                level: mb.mic_level,
                spectrum_packed: mb.mic_spectrum_packed,
                recorded_ms: mb.mic_recorded_ms,
            }
        })
    }

    pub fn plugin(&self) -> AudioPlugin<Self, 16> {
        AudioPlugin::with_capacity(self.clone(), &BANK)
    }

    /// Retained as a lightweight wake hook for symmetry with the Core 0 main loop; actual I2S TX/RX
    /// DMA servicing runs preemptively inside `audio_dma_task` on `FROM_CPU_INTR3` (`Priority2`).
    pub fn pump(&self) {}
}

impl ControlState {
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
}

impl AudioSink for Speaker {
    type Error = MixerError;

    fn start(&mut self, bank: &'static AudioBank) -> Result<(), Self::Error> {
        let mut out = self.0.borrow_mut();
        out.state = if out.codec_ready {
            AudioOutputState::Ready
        } else {
            AudioOutputState::Failed
        };
        AUDIO_OUTPUT_READY.store(out.state == AudioOutputState::Ready, Ordering::Release);
        let mut stale_clips: [Option<ClipOp>; CLIP_QUEUE_CAP] = [const { None }; CLIP_QUEUE_CAP];
        critical_section::with(|cs| {
            let mut mb = AUDIO_MAILBOX.borrow(cs).borrow_mut();
            mb.pending_bank = Some(bank);
            mb.cmd_head = 0;
            mb.cmd_tail = 0;
            mb.cmd_len = 0;
            let n = mb.clip_len;
            mb.clip_len = 0;
            for i in 0..n {
                stale_clips[i] = mb.clip_ops[i].take();
            }
            mb.mixer_spectrum_packed = 0;
        });
        // Drop any displaced `AudioClip`s OUTSIDE `critical_section::with` so `esp_alloc`
        // deallocation never executes while interrupts are globally masked.
        drop(stale_clips);
        AUDIO_WAKE.signal(());
        if out.is_output_audible() {
            out.pa_ctrl.set_high();
        } else {
            out.pa_ctrl.set_low();
        }
        Ok(())
    }

    fn submit(&mut self, command: AudioCommand) -> Result<(), Self::Error> {
        critical_section::with(|cs| {
            AUDIO_MAILBOX.borrow(cs).borrow_mut().push_cmd(command);
        });
        AUDIO_WAKE.signal(());
        Ok(())
    }

    fn load_clip(&mut self, id: ClipId, clip: AudioClip) -> Result<(), Self::Error> {
        if !self.0.borrow().codec_ready {
            return Ok(());
        }
        let op = ClipOp::Load(id, UniqueAudioClip(clip));
        let overflow =
            critical_section::with(|cs| AUDIO_MAILBOX.borrow(cs).borrow_mut().push_clip_op(op));
        AUDIO_WAKE.signal(());
        if let Err(retry_op) = overflow {
            // `AUDIO_WAKE.signal(())` outside `critical_section` immediately preempts Core 0
            // into `Priority2` `audio_dma_task`, draining `clip_ops`; retry once cleanly.
            let dropped = critical_section::with(|cs| {
                AUDIO_MAILBOX.borrow(cs).borrow_mut().push_clip_op(retry_op)
            });
            drop(dropped);
            AUDIO_WAKE.signal(());
        }
        Ok(())
    }

    fn unload_clip(&mut self, id: ClipId) -> Result<(), Self::Error> {
        if !self.0.borrow().codec_ready {
            return Ok(());
        }
        let op = ClipOp::Unload(id);
        let overflow =
            critical_section::with(|cs| AUDIO_MAILBOX.borrow(cs).borrow_mut().push_clip_op(op));
        AUDIO_WAKE.signal(());
        if let Err(retry_op) = overflow {
            let _ = critical_section::with(|cs| {
                AUDIO_MAILBOX.borrow(cs).borrow_mut().push_clip_op(retry_op)
            });
            AUDIO_WAKE.signal(());
        }
        Ok(())
    }

    fn spectrum_packed(&self) -> u64 {
        critical_section::with(|cs| AUDIO_MAILBOX.borrow(cs).borrow().mixer_spectrum_packed)
    }

    fn suspend(&mut self) {
        let mut out = self.0.borrow_mut();
        out.pa_ctrl.set_low();
        out.state = AudioOutputState::Suspended;
        AUDIO_OUTPUT_READY.store(false, Ordering::Release);
        AUDIO_WAKE.signal(());
    }

    fn resume(&mut self) -> Result<(), Self::Error> {
        let mut out = self.0.borrow_mut();
        if out.codec_ready {
            out.state = AudioOutputState::Ready;
            AUDIO_OUTPUT_READY.store(true, Ordering::Release);
            AUDIO_WAKE.signal(());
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
        AUDIO_OUTPUT_READY.store(false, Ordering::Release);
        AUDIO_WAKE.signal(());
    }

    fn state(&self) -> AudioOutputState {
        self.0.borrow().state
    }
}

#[embassy_executor::task]
async fn audio_dma_task(
    i2s: I2s<'static, Blocking>,
    bclk: GPIO37<'static>,
    ws: GPIO49<'static>,
    dout: GPIO52<'static>,
    din: GPIO40<'static>,
    mic_pcm: Vec<i16>,
) {
    let i2s = i2s.into_async();
    let tx = i2s
        .i2s_tx
        .with_bclk(bclk)
        .with_ws(ws)
        .with_dout(dout)
        .build();
    let rx = i2s.i2s_rx.with_din(din).build();

    // Heap-allocate engine struct once so the interrupt task stack stays tiny (lands in Region 0
    // fast internal HP SRAM heap; the 192 KiB `mic_pcm` buffer was pre-allocated in 8 MiB PSRAM).
    let mut engine = Box::new(AudioEngine::new(mic_pcm));

    // Static internal DMA-capable SRAM ring buffers (never placed in PSRAM).
    let mut tx_buffer = esp_hal::dma_tx_stream_buffer!(TX_DMA_BYTES, TX_DMA_CHUNK);
    tx_buffer.push_with(|bytes| {
        bytes.fill(0);
        bytes.len()
    });
    let rx_buffer = esp_hal::dma_rx_stream_buffer!(RX_DMA_BYTES, RX_DMA_CHUNK);

    let (mut playback, mut tx_prefilled) = match tx.write(tx_buffer) {
        Ok(stream) => (Playback::Playing(stream), false),
        Err((_, tx, buf)) => (Playback::Idle(tx, buf), true),
    };
    let mut tx_force_restart = false;
    let mut mic_rx = MicRx::Idle(rx, rx_buffer);
    let mut rx_last_data_ms: u64 = 0;
    let mut rx_warmup_skip: usize = 0;
    let mut rx_scratch = [0u8; 512];

    loop {
        let output_ready = AUDIO_OUTPUT_READY.load(Ordering::Acquire);

        // 1. Drain mailbox commands, clip ops, and mic state transitions under a brief critical section.
        let mut pending_cmds = [None; CMD_QUEUE_CAP];
        let mut cmd_count = 0usize;
        let mut pending_clips: [Option<ClipOp>; CLIP_QUEUE_CAP] = [const { None }; CLIP_QUEUE_CAP];
        let mut clip_count = 0usize;
        let (pending_bank, next_mic_ctl, next_reset_seq) = critical_section::with(|cs| {
            let mut mb = AUDIO_MAILBOX.borrow(cs).borrow_mut();
            let bank = mb.pending_bank.take();
            while cmd_count < CMD_QUEUE_CAP {
                if let Some(cmd) = mb.pop_cmd() {
                    pending_cmds[cmd_count] = Some(cmd);
                    cmd_count += 1;
                } else {
                    break;
                }
            }
            for i in 0..mb.clip_len {
                pending_clips[i] = mb.clip_ops[i].take();
            }
            clip_count = mb.clip_len;
            mb.clip_len = 0;
            (bank, mb.mic_ctl, mb.mic_reset_seq)
        });

        if let Some(bank) = pending_bank
            && let Ok(fresh) = AudioMixer::new(bank, RATE)
        {
            engine.mixer = fresh;
        }
        for op in pending_clips[..clip_count]
            .iter_mut()
            .filter_map(Option::take)
        {
            match op {
                ClipOp::Load(id, UniqueAudioClip(clip)) => engine.mixer.load_clip(id, clip),
                ClipOp::Unload(id) => engine.mixer.unload_clip(id),
            }
        }
        for cmd in pending_cmds[..cmd_count]
            .iter_mut()
            .filter_map(Option::take)
        {
            let _ = engine.mixer.apply(cmd);
        }

        if next_reset_seq != engine.mic_reset_seq {
            engine.mic_reset_seq = next_reset_seq;
            mic_rx = stop_mic_rx(mic_rx);
            engine.mic_spectrum.reset();
            engine.mic_play.active = false;
            engine.mic_pcm.clear();
            engine.mic_ctl = MicControl {
                play_rate: Fixed::ONE,
                ..MicControl::default()
            };
        }

        if next_mic_ctl != engine.mic_ctl {
            let prev = engine.mic_ctl;
            engine.mic_ctl = next_mic_ctl;
            let actions = plan_mic_sync(
                MicSyncState {
                    listening: prev.listening,
                    recording: prev.recording,
                    clear_seq: prev.clear_seq,
                    play_seq: prev.play_seq,
                },
                MicSyncState {
                    listening: next_mic_ctl.listening,
                    recording: next_mic_ctl.recording,
                    clear_seq: next_mic_ctl.clear_seq,
                    play_seq: next_mic_ctl.play_seq,
                },
                !engine.mic_pcm.is_empty(),
            );
            if actions.stop_playback {
                engine.mic_play.active = false;
            }
            if actions.clear_pcm {
                engine.mic_pcm.clear();
            }
            if actions.start_playback {
                engine
                    .mic_play
                    .start(next_mic_ctl.play_rate, &engine.mic_pcm);
            }
            if output_ready && actions.want_rx {
                if matches!(mic_rx, MicRx::Idle(_, _)) {
                    mic_rx = start_mic_rx(mic_rx);
                    rx_last_data_ms = now_ms();
                    rx_warmup_skip = 256; // discard ~10.6 ms I2S RX FIFO startup transient
                }
            } else {
                mic_rx = stop_mic_rx(mic_rx);
                engine.mic_spectrum.reset();
            }
        } else if !output_ready {
            mic_rx = stop_mic_rx(mic_rx);
            engine.mic_spectrum.reset();
        }

        // 2. Top up EVERY available byte in the circular TX DMA ring (handles wraparound completely).
        playback = match playback {
            Playback::Playing(mut stream) if !tx_force_restart && !stream.is_done() => {
                while stream.available_bytes() >= 4 {
                    let pushed = stream.push_with(|bytes| engine.fill(bytes, output_ready));
                    if pushed == 0 {
                        break;
                    }
                }
                Playback::Playing(stream)
            }
            other => {
                tx_force_restart = false;
                let (tx, mut buf) = match other {
                    Playback::Idle(tx, buf) => (tx, buf),
                    Playback::Playing(stream) => {
                        AUDIO_TX_RESTARTS.fetch_add(1, Ordering::Relaxed);
                        // `stop()` cleanly halts DMA and resets `DmaTxStreamBuf::pre_filled` via
                        // `from_view`, recovering immediately even on `TotalEof`/`DescriptorError`
                        // without blocking on `tx_idle`.
                        tx_prefilled = false;
                        stream.stop()
                    }
                };
                if !tx_prefilled {
                    buf.push_with(|bytes| engine.fill(bytes, output_ready));
                    tx_prefilled = true;
                }
                match tx.write(buf) {
                    Ok(stream) => {
                        tx_prefilled = false;
                        Playback::Playing(stream)
                    }
                    Err((_, tx, buf)) => Playback::Idle(tx, buf),
                }
            }
        };

        // 3. Drain active on-demand I2S RX mic DMA completely on every ~5 ms wakeup (zero overruns!).
        if output_ready && (engine.mic_ctl.listening || engine.mic_ctl.recording) {
            if matches!(mic_rx, MicRx::Idle(_, _)) {
                mic_rx = start_mic_rx(mic_rx);
                rx_last_data_ms = now_ms();
                rx_warmup_skip = 256;
            }
            if let MicRx::Active(stream) = &mut mic_rx {
                let mut got_bytes = 0usize;
                loop {
                    let n = stream.pop(&mut rx_scratch);
                    let aligned_rx = n & !3;
                    if aligned_rx == 0 {
                        break;
                    }
                    got_bytes += aligned_rx;
                    let cap = engine.mic_pcm.capacity().min(MAX_MIC_RECORD_SAMPLES);
                    for frame in rx_scratch[..aligned_rx].as_chunks::<4>().0 {
                        if rx_warmup_skip > 0 {
                            rx_warmup_skip -= 1;
                            continue;
                        }
                        let sample = i16::from_le_bytes([frame[0], frame[1]]);
                        engine.mic_spectrum.push(sample);
                        if engine.mic_ctl.recording && engine.mic_pcm.len() < cap {
                            engine.mic_pcm.push(sample);
                        }
                    }
                }
                let now = now_ms();
                if got_bytes > 0 {
                    rx_last_data_ms = now;
                } else if now.saturating_sub(rx_last_data_ms) >= 80 {
                    // NOTE: Do NOT restart on `stream.is_done()`! On ESP32-S31 (I2S v3),
                    // `rx_start(usize::MAX)` truncates into 16-bit `I2S_RX_EOF_NUM` (65,535 B),
                    // asserting `I2S_INT_RAW.rx_done` every 682.65 ms while GDMA is still streaming
                    // continuously. Only restart if no RX bytes arrive for 80 ms (true GDMA stall).
                    AUDIO_RX_RESTARTS.fetch_add(1, Ordering::Relaxed);
                    mic_rx = stop_mic_rx(mic_rx);
                    mic_rx = start_mic_rx(mic_rx);
                    rx_last_data_ms = now;
                    rx_warmup_skip = 256;
                }
            }
        }

        // 4. Publish live spectrum & recording telemetry back to Core 0.
        let mixer_spec = engine.mixer.spectrum_packed();
        let mic_lvl = engine.mic_spectrum.level();
        let mic_spec = engine.mic_spectrum.packed();
        let rec_ms = ((engine.mic_pcm.len() as u64 * 1000) / u64::from(RATE)) as u32;
        critical_section::with(|cs| {
            let mut mb = AUDIO_MAILBOX.borrow(cs).borrow_mut();
            mb.mixer_spectrum_packed = mixer_spec;
            mb.mic_level = mic_lvl;
            mb.mic_spectrum_packed = mic_spec;
            mb.mic_recorded_ms = rec_ms;
        });

        // 5. Sleep until GDMA finishes the next 512 B descriptor (~5.33 ms), Core 0 sends a
        //    command, or the 4 ms safety fallback expires. Surface `TotalEof`/`DescriptorError`
        //    immediately so TX restarts without stalling or discarding 32 ms of PCM.
        match &mut playback {
            Playback::Playing(stream) => {
                if !stream.is_done()
                    && stream.available_bytes() < 4
                    && let Either::First(Err(_)) = select(
                        stream.wait_for_available_async(),
                        select(AUDIO_WAKE.wait(), Timer::after(Duration::from_millis(4))),
                    )
                    .await
                {
                    tx_force_restart = true;
                }
            }
            Playback::Idle(_, _) => {
                let _ = select(AUDIO_WAKE.wait(), Timer::after(Duration::from_millis(4))).await;
            }
        }
    }
}

fn start_mic_rx(rx_state: MicRx) -> MicRx {
    match rx_state {
        MicRx::Active(stream) => MicRx::Active(stream),
        MicRx::Idle(rx, buf) => match rx.read(buf) {
            Ok(stream) => MicRx::Active(stream),
            Err((_, rx, buf)) => MicRx::Idle(rx, buf),
        },
    }
}

fn stop_mic_rx(rx_state: MicRx) -> MicRx {
    match rx_state {
        MicRx::Idle(rx, buf) => MicRx::Idle(rx, buf),
        MicRx::Active(stream) => {
            let (rx, buf) = stream.stop();
            MicRx::Idle(rx, buf)
        }
    }
}

/// Configure ES8311 as a 16-bit full-duplex Philips I2S DAC + ADC slave driven by
/// `MCLK = 6.144 MHz` (`256 * 24 kHz`), matching Espressif's `es8311.c` `coeff_div` table.
fn init_es8311_24k(i2c: &mut I2c<'static, Blocking>) -> (u16, bool) {
    let delay = Delay::new();
    let mut id_hi = [0u8; 1];
    let mut id_lo = [0u8; 1];
    let mut chip_id = 0u16;
    let mut probed = false;
    // Allow a brief retry window when called early in parallel boot right after
    // `VCC_3V3` / `CODEC_3V3` ramps up; verify the ES8311 ID family (`0x83xx`) rather
    // than accepting a mid-POR ACK returning `0x0000` / `0xFFFF`.
    for attempt in 0..4 {
        if i2c.write_read(ES8311_ADDR, &[0xFD], &mut id_hi).is_ok()
            && i2c.write_read(ES8311_ADDR, &[0xFE], &mut id_lo).is_ok()
        {
            let id = (u16::from(id_hi[0]) << 8) | u16::from(id_lo[0]);
            if id_hi[0] == 0x83 && id != 0xFFFF {
                chip_id = id;
                probed = true;
                break;
            }
        }
        if attempt < 3 {
            delay.delay_millis(5);
        }
    }
    if !probed {
        return (0, false);
    }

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
        (0x32, es8311_volume_reg(mirui_mosaico::DEFAULT_VOLUME)), // Stevens default (80% -> +2.5 dB)
    ];

    for &(reg, val) in INIT_SEQ {
        if i2c.write(ES8311_ADDR, &[reg, val]).is_err() {
            return (chip_id, false);
        }
    }
    delay.delay_millis(10);
    (chip_id, true)
}
