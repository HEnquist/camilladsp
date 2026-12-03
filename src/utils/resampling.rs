use crate::CamillaFloat;
use crate::ProcessingParameters;
use crate::audiochunk::AudioChunk;
use crate::config;
use crate::utils::stash::{container_from_stash, recycle_container, vec_from_stash};
use audioadapter_buffers::direct::{
    InterleavedSlice, SequentialSliceOfVecs, SparseSequentialSliceOfVecs,
};
use rubato::{
    Async, Fft, FixedAsync, FixedSync, Indexing, PolynomialDegree, ResampleResult, Resampler,
    SincInterpolationParameters, SincInterpolationType, Slip, WindowFunction,
};
use std::sync::Arc;
use std::time::Instant;

const LOAD_WARN_CONSECUTIVE_CHUNKS: usize = 10;

/// Wraps a `rubato` resampler for processing [`AudioChunk`]s and tracking resampler load.
pub struct ChunkResampler {
    pub resampler: Box<dyn Resampler<CamillaFloat>>,
    pub indexing: Indexing,
    pub secs_per_chunk: f32,
    pub overloaded_chunks: usize,
    pub processing_params: Arc<ProcessingParameters>,
    chunksize: usize,
    /// The relative ratio rate adjust asked for, which a slip is applied on top of.
    base_ratio: f64,
    /// Frames still to slip, positive to drop and negative to insert.
    slip_remaining: i64,
}

/// How fast a slip moves the stream, as a fraction of the rate.
/// Kept below the 0.39 % that a `Slip` resampler can do at its worst chunk size.
const SLIP_RATE: f64 = 0.003;

/// Returns `true` if the resampler configuration supports runtime rate adjustment.
///
/// This covers the asynchronous algorithms and the `Slip` resampler, all of which can have
/// their ratio adjusted at runtime for clock drift compensation.
pub fn resampler_is_async(conf: &Option<config::Resampler>) -> bool {
    matches!(
        &conf,
        Some(config::Resampler::AsyncSinc { .. })
            | Some(config::Resampler::AsyncPoly { .. })
            | Some(config::Resampler::Slip)
    )
}

/// Build `rubato` [`SincInterpolationParameters`] from a config profile or free parameters.
pub fn new_async_sinc_parameters(
    resampler_conf: &config::AsyncSincParameters,
) -> SincInterpolationParameters {
    match &resampler_conf {
        config::AsyncSincParameters::Profile {
            profile: config::AsyncSincProfile::VeryFast,
        } => {
            let sinc_len = 64;
            let oversampling_factor = 1024;
            let interpolation = SincInterpolationType::Linear;
            let window = WindowFunction::Hann2;
            SincInterpolationParameters {
                sinc_len,
                f_cutoff: None,
                oversampling_factor,
                interpolation,
                window,
            }
        }
        config::AsyncSincParameters::Profile {
            profile: config::AsyncSincProfile::Fast,
        } => {
            let sinc_len = 128;
            let oversampling_factor = 1024;
            let interpolation = SincInterpolationType::Linear;
            let window = WindowFunction::Blackman2;
            SincInterpolationParameters {
                sinc_len,
                f_cutoff: None,
                oversampling_factor,
                interpolation,
                window,
            }
        }
        config::AsyncSincParameters::Profile {
            profile: config::AsyncSincProfile::Balanced,
        } => {
            let sinc_len = 192;
            let oversampling_factor = 512;
            let interpolation = SincInterpolationType::Quadratic;
            let window = WindowFunction::BlackmanHarris2;
            SincInterpolationParameters {
                sinc_len,
                f_cutoff: None,
                oversampling_factor,
                interpolation,
                window,
            }
        }
        config::AsyncSincParameters::Profile {
            profile: config::AsyncSincProfile::Accurate,
        } => {
            let sinc_len = 256;
            let oversampling_factor = 256;
            let interpolation = SincInterpolationType::Cubic;
            let window = WindowFunction::BlackmanHarris2;
            SincInterpolationParameters {
                sinc_len,
                f_cutoff: None,
                oversampling_factor,
                interpolation,
                window,
            }
        }
        config::AsyncSincParameters::Free {
            sinc_len,
            window,
            f_cutoff,
            interpolation,
            oversampling_factor,
        } => {
            let interpolation = match interpolation {
                config::AsyncSincInterpolation::Nearest => SincInterpolationType::Nearest,
                config::AsyncSincInterpolation::Linear => SincInterpolationType::Linear,
                config::AsyncSincInterpolation::Quadratic => SincInterpolationType::Quadratic,
                config::AsyncSincInterpolation::Cubic => SincInterpolationType::Cubic,
            };

            let wind = match window {
                config::AsyncSincWindow::Hann => WindowFunction::Hann,
                config::AsyncSincWindow::Hann2 => WindowFunction::Hann2,
                config::AsyncSincWindow::Blackman => WindowFunction::Blackman,
                config::AsyncSincWindow::Blackman2 => WindowFunction::Blackman2,
                config::AsyncSincWindow::BlackmanHarris => WindowFunction::BlackmanHarris,
                config::AsyncSincWindow::BlackmanHarris2 => WindowFunction::BlackmanHarris2,
            };
            SincInterpolationParameters {
                sinc_len: *sinc_len,
                f_cutoff: f_cutoff.map(|cutoff| cutoff.get()),
                oversampling_factor: *oversampling_factor,
                interpolation,
                window: wind,
            }
        }
    }
}

/// Construct a [`ChunkResampler`] from the configuration, or `None` if no resampling is needed.
pub fn new_resampler(
    resampler_conf: &Option<config::Resampler>,
    num_channels: usize,
    samplerate: usize,
    capture_samplerate: usize,
    chunksize: usize,
    processing_params: Arc<ProcessingParameters>,
) -> Option<ChunkResampler> {
    let secs_per_chunk = chunksize as f32 / samplerate as f32;
    let indexing = Indexing {
        input_offset: 0,
        output_offset: 0,
        partial_len: None,
        active_channels_mask: Some(vec![true; num_channels]),
    };
    let resampler: Box<dyn Resampler<CamillaFloat>> = match &resampler_conf {
        Some(config::Resampler::AsyncSinc(parameters)) => {
            let sinc_params = new_async_sinc_parameters(parameters);
            debug!(
                "Creating asynchronous resampler with parameters: {:?}",
                sinc_params
            );
            Box::new(
                Async::<CamillaFloat>::new_sinc(
                    samplerate as f64 / capture_samplerate as f64,
                    1.1,
                    &sinc_params,
                    chunksize,
                    num_channels,
                    FixedAsync::Output,
                )
                .unwrap(),
            )
        }
        Some(config::Resampler::AsyncPoly { interpolation }) => {
            let degree = match interpolation {
                config::AsyncPolyInterpolation::Linear => PolynomialDegree::Linear,
                config::AsyncPolyInterpolation::Cubic => PolynomialDegree::Cubic,
                config::AsyncPolyInterpolation::Quintic => PolynomialDegree::Quintic,
                config::AsyncPolyInterpolation::Septic => PolynomialDegree::Septic,
            };
            Box::new(
                Async::<CamillaFloat>::new_poly(
                    samplerate as f64 / capture_samplerate as f64,
                    1.1,
                    degree,
                    chunksize,
                    num_channels,
                    FixedAsync::Output,
                )
                .unwrap(),
            )
        }
        Some(config::Resampler::Synchronous) => Box::new(
            Fft::<CamillaFloat>::new(
                capture_samplerate,
                samplerate,
                chunksize,
                num_channels,
                FixedSync::Output,
            )
            .unwrap(),
        ),
        Some(config::Resampler::Slip) => Box::new(
            Slip::<CamillaFloat>::new(chunksize, num_channels, FixedAsync::Output).unwrap(),
        ),
        None => return None,
    };
    Some(ChunkResampler {
        resampler,
        indexing,
        secs_per_chunk,
        overloaded_chunks: 0,
        processing_params,
        chunksize,
        base_ratio: 1.0,
        slip_remaining: 0,
    })
}

/// The resampler a capture device uses: the configured one, or a `Slip` when there is none
/// and the capture has a clock of its own.
///
/// The `Slip` passes the audio through untouched, except while it slips frames to bring the
/// playback level to its target after a restart, see [`ChunkResampler::start_slip`].
/// Without a configured resampler the capture and playback rates are the same, as `Slip`
/// requires.
pub fn capture_resampler(
    configured: &Option<config::Resampler>,
    has_own_clock: bool,
) -> Option<config::Resampler> {
    match configured {
        Some(resampler) => Some(*resampler),
        None if has_own_clock => Some(config::Resampler::Slip),
        None => None,
    }
}

/// The longest capture chunk the devices can deliver: the most input the
/// configured resampler can ask for, or the chunksize when there is none.
///
/// The number only exists once a resampler is built, so this builds one and
/// throws it away. Meant for a control thread, never an audio thread.
pub fn max_capture_frames(devices: &config::Devices) -> usize {
    let chunksize = devices.chunksize();
    new_resampler(
        &capture_resampler(&devices.resampler, devices.capture.has_own_clock()),
        devices.capture.channels(),
        devices.samplerate(),
        devices.capture_samplerate(),
        chunksize,
        Arc::new(ProcessingParameters::default()),
    )
    .map_or(chunksize, |resampler| {
        resampler.resampler.input_frames_max().max(chunksize)
    })
}

impl ChunkResampler {
    /// Adjust the resample ratio relative to the original ratio.
    ///
    /// Only asynchronous resamplers support this. For a synchronous resampler this is a no-op
    /// that returns `Ok`, matching the previous behavior where callers guard on `async_src`.
    pub fn set_resample_ratio_relative(
        &mut self,
        rel_ratio: f64,
        ramp: bool,
    ) -> ResampleResult<()> {
        self.base_ratio = rel_ratio;
        self.apply_ratio(ramp)
    }

    /// Slip the stream by `frames`, positive to drop and negative to insert.
    ///
    /// The ratio is moved away from what rate adjust set by [`SLIP_RATE`] until the frames
    /// taken in and the frames put out differ by `frames`, and is then put back.
    /// The last chunk of a slip uses a ratio that makes the total come out right.
    pub fn start_slip(&mut self, frames: i64) {
        if self.resampler.as_adjustable().is_none() {
            debug!("A synchronous resampler can not slip, ignoring a slip of {frames} frames.");
            return;
        }
        debug!("Slipping {frames} frames.");
        self.slip_remaining = frames;
        if self.apply_ratio(true).is_err() {
            debug!("The resampler can not slip that fast, ignoring the slip.");
            self.slip_remaining = 0;
            self.apply_ratio(true).unwrap_or(());
        }
    }

    /// Set the ratio rate adjust asked for, with the slip in progress on top.
    fn apply_ratio(&mut self, ramp: bool) -> ResampleResult<()> {
        let chunksize = self.chunksize as f64;
        let per_chunk = (self.slip_remaining.unsigned_abs() as f64).min(SLIP_RATE * chunksize);
        // Dropping takes in more frames than it puts out, which is a lower ratio.
        let factor = match self.slip_remaining.signum() {
            1 => chunksize / (chunksize + per_chunk),
            -1 => chunksize / (chunksize - per_chunk),
            _ => 1.0,
        };
        let rel_ratio = self.base_ratio * factor;
        match self.resampler.as_adjustable() {
            Some(adjustable) => adjustable.set_resample_ratio_relative(rel_ratio, ramp),
            None => Ok(()),
        }
    }

    /// Count the frames a chunk slipped, and end the slip when they add up.
    fn update_slip(&mut self, frames_in: usize, frames_out: usize) {
        if self.slip_remaining == 0 {
            return;
        }
        let slipped = frames_in as i64 - frames_out as i64;
        let remaining = self.slip_remaining - slipped;
        if remaining == 0 || remaining.signum() != self.slip_remaining.signum() {
            debug!("Slip done, {remaining} frames off.");
            self.slip_remaining = 0;
        } else {
            self.slip_remaining = remaining;
        }
        self.apply_ratio(true).unwrap_or(());
    }

    /// Resample `chunk` in place to `chunksize` output frames across `channels` channels.
    pub fn resample_chunk(&mut self, chunk: &mut AudioChunk, chunksize: usize, channels: usize) {
        let start = Instant::now();
        let frames_in = chunk.frames;
        chunk.update_channel_mask(self.indexing.active_channels_mask.as_mut().unwrap());
        let mut new_waves = container_from_stash(channels);
        for wave in &chunk.waveforms {
            if !wave.is_empty() {
                new_waves.push(vec_from_stash(chunksize));
            } else {
                new_waves.push(vec_from_stash(0));
            }
        }
        let adapter_in = SparseSequentialSliceOfVecs::new(
            &chunk.waveforms,
            channels,
            chunk.frames,
            self.indexing.active_channels_mask.as_ref().unwrap(),
        )
        .unwrap();
        let mut adapter_out = SparseSequentialSliceOfVecs::new_mut(
            &mut new_waves,
            channels,
            chunksize,
            self.indexing.active_channels_mask.as_ref().unwrap(),
        )
        .unwrap();
        self.resampler
            .process_into_buffer(&adapter_in, &mut adapter_out, Some(&self.indexing))
            .unwrap();
        if chunk.valid_frames < chunk.frames {
            chunk.valid_frames = (chunksize * chunk.valid_frames) / chunk.frames;
        } else {
            chunk.valid_frames = chunksize;
        }
        chunk.frames = chunksize;
        let old_waves = std::mem::replace(&mut chunk.waveforms, new_waves);
        recycle_container(old_waves);
        self.update_slip(frames_in, chunksize);

        let secs_elapsed = start.elapsed().as_secs_f32();
        let load = 100.0 * secs_elapsed / self.secs_per_chunk;
        self.processing_params.set_resampler_load(load);
        trace!("Resampling load: {load}%");
        if load > 100.0 {
            self.overloaded_chunks += 1;
            if self.overloaded_chunks == LOAD_WARN_CONSECUTIVE_CHUNKS {
                warn!(
                    "Resampling load has been above 100% for {} consecutive chunks (current: {load}%)",
                    LOAD_WARN_CONSECUTIVE_CHUNKS
                );
            }
        } else {
            self.overloaded_chunks = 0;
        }
    }

    pub fn pump_silence(&mut self, channels: usize, chunksize: usize) -> Vec<Vec<CamillaFloat>> {
        let mut new_waves = Vec::with_capacity(channels);
        for _ in 0..channels {
            new_waves.push(vec![0.0; chunksize]);
        }
        let dummy_data = Vec::new();
        let adapter_in = InterleavedSlice::new(&dummy_data, channels, 0).unwrap();
        let mut adapter_out =
            SequentialSliceOfVecs::new_mut(&mut new_waves, channels, chunksize).unwrap();
        // create earlier and reuse
        let indexing = rubato::Indexing {
            input_offset: 0,
            output_offset: 0,
            partial_len: Some(0),
            active_channels_mask: None,
        };
        self.resampler
            .process_into_buffer(&adapter_in, &mut adapter_out, Some(&indexing))
            .unwrap();
        new_waves
    }
}
