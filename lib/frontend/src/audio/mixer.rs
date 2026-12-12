use std::{collections::HashMap, sync::Mutex};

use fluxemu_audio::{FrameIterator, FromSample, Nearest, SampleFormat};
use fluxemu_runtime::{ResourcePath, machine::RuntimeGuard};
use nalgebra::SVector;
use ringbuffer::{AllocRingBuffer, RingBuffer};
use rustc_hash::FxBuildHasher;

#[derive(Debug, Default)]
struct ProducerState {
    interpolaters: HashMap<ResourcePath, Nearest<f32, 1>, FxBuildHasher>,
    mixed_frames: Vec<SVector<f32, 2>>,
}

#[derive(Debug)]
struct OutputState {
    audio_ring: AllocRingBuffer<SVector<f32, 2>>,
    volume: f32,
}

#[derive(Debug)]
pub struct AudioMixer {
    output_sample_rate: f32,
    producer: Mutex<ProducerState>,
    output: Mutex<OutputState>,
}

impl AudioMixer {
    pub fn new(sample_rate: f32, volume: f32) -> Self {
        Self {
            output_sample_rate: sample_rate,
            producer: Mutex::default(),
            output: Mutex::new(OutputState {
                audio_ring: AllocRingBuffer::new(sample_rate as usize * 10),
                volume,
            }),
        }
    }

    pub fn clear(&self) {
        self.output.lock().unwrap().audio_ring.clear();
    }

    pub fn set_volume(&self, volume: f32) {
        self.output.lock().unwrap().volume = volume;
    }

    pub fn discard_machine_samples(&self, runtime_guard: &RuntimeGuard<'_>) {
        for audio_stream_path in runtime_guard.audio_outputs() {
            let Some(component_path) = audio_stream_path.parent() else {
                continue;
            };

            runtime_guard
                .component_registry()
                .interact_dyn(
                    component_path,
                    runtime_guard.safe_advance_timestamp(),
                    |component| {
                        component
                            .get_audio_channel(audio_stream_path.name())
                            .audio_ring
                            .clear();
                    },
                )
                .unwrap();
        }
    }

    pub fn extract_machine_samples(&self, runtime_guard: &RuntimeGuard<'_>, speed: f32) {
        let mut producer = self.producer.lock().unwrap();
        let ProducerState {
            interpolaters,
            mixed_frames,
        } = &mut *producer;

        mixed_frames.clear();

        let audio_outputs = runtime_guard.audio_outputs();
        let mut stream_count = 0usize;

        for audio_stream_path in audio_outputs {
            let Some(component_path) = audio_stream_path.parent() else {
                continue;
            };

            stream_count += 1;

            runtime_guard
                .component_registry()
                .interact_dyn(
                    component_path,
                    runtime_guard.safe_advance_timestamp(),
                    |component| {
                        let source = component.get_audio_channel(audio_stream_path.name());
                        let source_rate = source.sample_rate * speed;

                        let interpolater = interpolaters
                            .entry(audio_stream_path.clone())
                            .or_insert_with(|| Nearest::new(source_rate, self.output_sample_rate));

                        // Audio output changed its sample rate, reset the interpolater
                        if source_rate != interpolater.source_rate() {
                            *interpolater = Nearest::new(source_rate, self.output_sample_rate);
                        }

                        let frames = source
                            .audio_ring
                            .drain()
                            .resample(interpolater)
                            .remix::<2>();

                        for (index, frame) in frames.enumerate() {
                            if let Some(slot) = mixed_frames.get_mut(index) {
                                *slot += frame;
                            } else {
                                mixed_frames.push(frame);
                            }
                        }
                    },
                )
                .unwrap();
        }

        if mixed_frames.is_empty() {
            return;
        }

        if stream_count > 1 {
            let scale = 1.0 / stream_count as f32;
            for frame in mixed_frames.iter_mut() {
                *frame *= scale;
            }
        }

        self.output
            .lock()
            .unwrap()
            .audio_ring
            .extend(mixed_frames.drain(..));
    }

    pub fn write_buffer<S: SampleFormat + FromSample<f32>, const CHANNELS: usize>(
        &self,
        buffer: &mut [SVector<S, CHANNELS>],
    ) {
        let mut output = self.output.lock().unwrap();
        let volume = output.volume.max(0.0);

        for (dst, src) in buffer.iter_mut().zip(
            output
                .audio_ring
                .drain()
                .amplify(volume)
                .pad()
                .rescale::<S>()
                .remix(),
        ) {
            *dst = src;
        }
    }
}
