//! Optional Philips I²S output. The peripheral and DMA memory belong to the
//! board, so rebuilding a preview never reacquires pins or allocates buffers.

use alloc::{boxed::Box, rc::Rc};
use core::cell::RefCell;
use esp_hal::{
    Blocking,
    dma::{DmaDescriptor, DmaTxStreamBuf, aligned::InternalMemory},
    i2s::master::{Channels, DataFormat, I2s, I2sTx, I2sTxDmaTransfer, TdmConfig},
    peripherals::{DMA_CH0, GPIO0, GPIO1, GPIO10, I2S0},
    time::Rate,
};
use mirui::{
    app::plugins::AudioPlugin,
    audio::{AudioBank, AudioCommand, AudioMixer, AudioOutputState, AudioSink, MixerError},
};

const RATE: u32 = 16_000;
const DMA_BYTES: usize = 2048; // 32 ms of signed 16-bit stereo.
static BANK: AudioBank = AudioBank::new(&[]);

type Tx = I2sTx<'static, Blocking>;
type Stream = I2sTxDmaTransfer<'static, Blocking, DmaTxStreamBuf>;

enum Playback {
    Idle(Tx, DmaTxStreamBuf),
    Playing(Stream),
}

struct Output {
    playback: Option<Playback>,
    mixer: AudioMixer<4>,
    state: AudioOutputState,
}

#[derive(Clone)]
pub struct Speaker(Rc<RefCell<Output>>);

impl Speaker {
    pub fn new(
        i2s: I2S0<'static>,
        dma: DMA_CH0<'static>,
        bclk: GPIO0<'static>,
        ws: GPIO1<'static>,
        data: GPIO10<'static>,
    ) -> Self {
        let config = TdmConfig::new_tdm_philips()
            .with_sample_rate(Rate::from_hz(RATE))
            .with_channels(Channels::STEREO)
            .with_data_format(DataFormat::Data16Channel16);
        let tx = I2s::new(i2s, dma, config)
            .expect("I2S configuration")
            .i2s_tx
            .with_bclk(bclk)
            .with_ws(ws)
            .with_dout(data)
            .build();

        // The HAL owns these aligned slices for the lifetime of the peripheral.
        let (descriptors, samples) = Box::leak(Box::new((
            InternalMemory::new([DmaDescriptor::EMPTY; 4]),
            InternalMemory::new([0u8; DMA_BYTES]),
        )));
        let buffer =
            DmaTxStreamBuf::new(descriptors.get_mut().unsize(), samples.get_mut().unsize())
                .expect("audio DMA memory");
        Self(Rc::new(RefCell::new(Output {
            playback: Some(Playback::Idle(tx, buffer)),
            mixer: AudioMixer::new(&BANK, RATE).unwrap(),
            state: AudioOutputState::Stopped,
        })))
    }

    pub fn plugin(&self) -> AudioPlugin<Self, 8> {
        AudioPlugin::with_capacity(self.clone(), &BANK)
    }

    /// Called even when the preview has no dirty pixels.
    pub fn pump(&self) {
        let mut output = self.0.borrow_mut();
        if output.state != AudioOutputState::Ready {
            return;
        }
        let playback = output.playback.take().expect("DMA ownership");
        output.playback = Some(output.refill(playback));
    }
}

impl Output {
    fn refill(&mut self, playback: Playback) -> Playback {
        let (tx, mut buffer) = match playback {
            Playback::Idle(tx, buffer) => (tx, buffer),
            Playback::Playing(mut stream) if !stream.is_done() => {
                if self.mixer.active_voice_count() != 0 {
                    stream.push_with(|bytes| self.fill(bytes));
                }
                return Playback::Playing(stream);
            }
            Playback::Playing(stream) => {
                let (result, tx, buffer) = stream.wait();
                if result.is_err() {
                    self.state = AudioOutputState::Failed;
                    return Playback::Idle(tx, buffer);
                }
                (tx, buffer)
            }
        };
        if self.mixer.active_voice_count() == 0 {
            return Playback::Idle(tx, buffer);
        }
        buffer.push_with(|bytes| self.fill(bytes));
        match tx.write(buffer) {
            Ok(stream) => Playback::Playing(stream),
            Err((_, tx, buffer)) => {
                self.state = AudioOutputState::Failed;
                Playback::Idle(tx, buffer)
            }
        }
    }

    fn fill(&mut self, bytes: &mut [u8]) -> usize {
        let mut samples = [0i16; 32];
        for block in bytes.chunks_mut(samples.len() * 4) {
            let samples = &mut samples[..block.len() / 4];
            self.mixer.render_mono(samples);
            for (frame, sample) in block.as_chunks_mut::<4>().0.iter_mut().zip(samples) {
                let [lo, hi] = sample.to_le_bytes();
                *frame = [lo, hi, lo, hi];
            }
        }
        bytes.len()
    }

    fn silence(&mut self) {
        self.playback = self.playback.take().map(|playback| match playback {
            Playback::Playing(stream) => {
                let (tx, buffer) = stream.stop();
                Playback::Idle(tx, buffer)
            }
            idle => idle,
        });
    }
}

impl AudioSink for Speaker {
    type Error = MixerError;

    fn start(&mut self, bank: &'static AudioBank) -> Result<(), Self::Error> {
        let mut output = self.0.borrow_mut();
        output.mixer = AudioMixer::new(bank, RATE)?;
        output.state = AudioOutputState::Ready;
        Ok(())
    }

    fn submit(&mut self, command: AudioCommand) -> Result<(), Self::Error> {
        let mut output = self.0.borrow_mut();
        if matches!(
            command,
            AudioCommand::StopAll | AudioCommand::SetMuted(true)
        ) {
            output.silence();
        }
        output.mixer.apply(command)
    }

    fn suspend(&mut self) {
        let mut output = self.0.borrow_mut();
        output.silence();
        output.state = AudioOutputState::Suspended;
    }

    fn resume(&mut self) -> Result<(), Self::Error> {
        self.0.borrow_mut().state = AudioOutputState::Ready;
        Ok(())
    }

    fn stop(&mut self) {
        self.suspend();
        self.0.borrow_mut().state = AudioOutputState::Stopped;
    }

    fn state(&self) -> AudioOutputState {
        self.0.borrow().state
    }
}
