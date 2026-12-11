//! Streaming conversions of the mix (48 kHz stereo) to its two outputs.
//!
//! - [`MicResampler`]: to the microphone ring, mono at the ring's rate
//!   (the microphone's), by a fixed-ratio FFT resampler.
//! - [`MonitorResampler`]: to the headphones, at the device's rate and
//!   channel count, by an adjustable resampler whose ratio the
//!   [`crate::drift::DriftController`] nudges.

use std::collections::VecDeque;

use rubato::audioadapter_buffers::direct::InterleavedSlice;
use rubato::{Async, Fft, FixedAsync, FixedSync, PolynomialDegree, Resampler};

use crate::decode::sanitize;
use crate::drift::MAX_CORRECTION;
use crate::{CHANNELS, RATE};

/// Input frames of one step of the microphone resampler (10 ms).
const MIC_CHUNK: usize = 480;
/// Lowest and highest device rates accepted.
const MIN_RATE: u32 = 8_000;
const MAX_RATE: u32 = 384_000;

fn check_rate(rate: u32) -> Result<(), String> {
    if (MIN_RATE..=MAX_RATE).contains(&rate) {
        Ok(())
    } else {
        Err(format!("fréquence non prise en charge : {rate} Hz"))
    }
}

/// Interleaved stereo to mono, `(left + right) / 2`: what the microphone
/// gets of the mix.
pub(crate) fn downmix(stereo: &[f32]) -> impl Iterator<Item = f32> + '_ {
    stereo
        .as_chunks::<CHANNELS>()
        .0
        .iter()
        .map(|frame| (frame[0] + frame[1]) * 0.5)
}

/// 48 kHz stereo to mono at the ring's rate.
pub struct MicResampler {
    rate: u32,
    /// `None` at 48 kHz: the mono mix goes straight out.
    resampler: Option<Fft<f32>>,
    /// Mono input at 48 kHz waiting for a full step.
    staged: Vec<f32>,
    /// Scratch output of one step.
    scratch: Vec<f32>,
    out: VecDeque<f32>,
}

impl MicResampler {
    /// `rate`: the ring's sample rate.
    pub fn new(rate: u32) -> Result<MicResampler, String> {
        check_rate(rate)?;
        let resampler = if rate == RATE {
            None
        } else {
            let resampler =
                Fft::<f32>::new(RATE as usize, rate as usize, MIC_CHUNK, 1, FixedSync::Input)
                    .map_err(|error| error.to_string())?;
            Some(resampler)
        };
        let scratch = vec![0.0; resampler.as_ref().map_or(0, |r| r.output_frames_max())];
        Ok(MicResampler {
            rate,
            resampler,
            staged: Vec::with_capacity(MIC_CHUNK * 2),
            scratch,
            out: VecDeque::new(),
        })
    }

    pub fn rate(&self) -> u32 {
        self.rate
    }

    /// Converts interleaved stereo frames at 48 kHz; the result waits for
    /// [`MicResampler::pop`].
    pub fn push(&mut self, stereo: &[f32]) {
        let mono = downmix(stereo);
        let Some(resampler) = self.resampler.as_mut() else {
            self.out.extend(mono);
            return;
        };
        self.staged.extend(mono);
        loop {
            let needed = resampler.input_frames_next();
            if needed == 0 || self.staged.len() < needed {
                return;
            }
            let Ok(input) = InterleavedSlice::new(&self.staged[..needed], 1, needed) else {
                return;
            };
            let frames = self.scratch.len();
            let Ok(mut output) = InterleavedSlice::new_mut(&mut self.scratch, 1, frames) else {
                return;
            };
            match resampler.process_into_buffer(&input, &mut output, None) {
                Ok((used, made)) => {
                    self.out
                        .extend(self.scratch[..made].iter().map(|&x| sanitize(x)));
                    self.staged.drain(..used.min(self.staged.len()));
                }
                Err(_) => {
                    // Never with the buffers sized as asked: drop the step
                    // rather than loop.
                    self.staged.drain(..needed);
                }
            }
        }
    }

    /// The next mono sample at the ring's rate.
    pub fn pop(&mut self) -> Option<f32> {
        self.out.pop_front()
    }

    /// Samples converted and not popped yet.
    pub fn queued(&self) -> usize {
        self.out.len()
    }

    /// Drops the oldest converted samples beyond `most`.
    pub fn keep_at_most(&mut self, most: usize) {
        let extra = self.out.len().saturating_sub(most);
        self.out.drain(..extra);
    }

    /// Drops everything pending.
    pub fn clear(&mut self) {
        self.out.clear();
        self.staged.clear();
        if let Some(resampler) = self.resampler.as_mut() {
            resampler.reset();
        }
    }
}

/// 48 kHz stereo to the headphones' format, with an adjustable ratio.
pub struct MonitorResampler {
    rate: u32,
    channels: usize,
    resampler: Async<f32>,
    /// Stereo input of one step.
    input: Vec<f32>,
    /// Stereo output of one step, at the device's rate.
    output: Vec<f32>,
    /// Frames of `output` not written yet: `output[next..made]`.
    next: usize,
    made: usize,
}

impl MonitorResampler {
    pub fn new(device_rate: u32, channels: usize) -> Result<MonitorResampler, String> {
        check_rate(device_rate)?;
        if channels == 0 {
            return Err("aucun canal".to_owned());
        }
        // A step of 5 ms of the device.
        let chunk = (device_rate / 200).max(32) as usize;
        let ratio = f64::from(device_rate) / f64::from(RATE);
        let resampler = Async::<f32>::new_poly(
            ratio,
            1.0 + 4.0 * MAX_CORRECTION,
            PolynomialDegree::Cubic,
            chunk,
            CHANNELS,
            FixedAsync::Output,
        )
        .map_err(|error| error.to_string())?;
        let input = vec![0.0; resampler.input_frames_max() * CHANNELS];
        let output = vec![0.0; resampler.output_frames_max() * CHANNELS];
        Ok(MonitorResampler {
            rate: device_rate,
            channels,
            resampler,
            input,
            output,
            next: 0,
            made: 0,
        })
    }

    /// `(rate, channels)` of the device.
    pub fn format(&self) -> (u32, usize) {
        (self.rate, self.channels)
    }

    /// Input consumed per output frame × `1 + correction`.
    pub fn set_correction(&mut self, correction: f64) {
        let correction = if correction.is_finite() {
            correction.clamp(-MAX_CORRECTION, MAX_CORRECTION)
        } else {
            0.0
        };
        if let Some(adjustable) = self.resampler.as_adjustable() {
            // Within the bounds given at construction: never refused.
            let _ = adjustable.set_resample_ratio_relative(1.0 / (1.0 + correction), true);
        }
    }

    /// Fills `out` (interleaved device frames) from `fifo` (interleaved
    /// stereo at 48 kHz) and returns the frames written: fewer than asked
    /// when `fifo` ran out (the rest of `out` is left as it was).
    pub fn fill(&mut self, fifo: &mut VecDeque<f32>, out: &mut [f32]) -> usize {
        let wanted = out.len() / self.channels;
        let mut written = 0;
        while written < wanted {
            if self.next == self.made && !self.step(fifo) {
                break;
            }
            let frame = &self.output[self.next * CHANNELS..(self.next + 1) * CHANNELS];
            let (left, right) = (sanitize(frame[0]), sanitize(frame[1]));
            let device = &mut out[written * self.channels..(written + 1) * self.channels];
            if let [only] = device {
                *only = (left + right) * 0.5;
            } else {
                device.fill(0.0);
                device[0] = left;
                device[1] = right;
            }
            self.next += 1;
            written += 1;
        }
        written
    }

    /// Converts one step from `fifo`; `false` when it holds too little.
    fn step(&mut self, fifo: &mut VecDeque<f32>) -> bool {
        let needed = self.resampler.input_frames_next();
        if fifo.len() / CHANNELS < needed {
            return false;
        }
        for (slot, sample) in self.input.iter_mut().zip(fifo.drain(..needed * CHANNELS)) {
            *slot = sample;
        }
        let input_frames = self.input.len() / CHANNELS;
        let output_frames = self.output.len() / CHANNELS;
        let (Ok(input), Ok(mut output)) = (
            InterleavedSlice::new(&self.input[..], CHANNELS, input_frames),
            InterleavedSlice::new_mut(&mut self.output[..], CHANNELS, output_frames),
        ) else {
            return false;
        };
        match self
            .resampler
            .process_into_buffer(&input, &mut output, None)
        {
            Ok((_, made)) => {
                self.next = 0;
                self.made = made;
                made > 0
            }
            Err(_) => false,
        }
    }

    /// Input frames the next conversion step needs.
    pub fn input_needed(&self) -> usize {
        self.resampler.input_frames_next()
    }

    /// Converted frames waiting to be written.
    pub fn buffered(&self) -> usize {
        self.made - self.next
    }
}
