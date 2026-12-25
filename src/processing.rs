// CamillaDSP - A flexible tool for processing audio
// Copyright (C) 2026 Henrik Enquist
//
// This file is part of CamillaDSP.
//
// CamillaDSP is free software; you can redistribute it and/or modify it
// under the terms of either:
//
// a) the GNU General Public License version 3,
//    or
// b) the Mozilla Public License Version 2.0.
//
// You should have received copies of the GNU General Public License and the
// Mozilla Public License along with this program. If not, see
// <https://www.gnu.org/licenses/> and <https://www.mozilla.org/MPL/2.0/>.

use crate::audiodevice::*;
use crate::config;
use crate::filters::fftconv::ConvCoeffCache;
use crate::pipeline;
use crate::processors::filewriter::WriterPool;
use crate::utils::audio_workgroup;
use crate::utils::rt_channel::SendTimeoutError;
use crate::utils::rt_priority::{
    demote_current_thread_from_real_time, promote_current_thread_to_real_time,
};
use crate::{ProcessingParameters, SHUTDOWN_REQUESTED};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::Instant;

fn forward_to_playback(tx_pb: &AudioSender, msg: AudioMessage) -> bool {
    let is_droppable = !matches!(msg, AudioMessage::EndOfStream);
    let mut pending = msg;
    loop {
        match tx_pb.send_timeout(pending, std::time::Duration::from_millis(20)) {
            Ok(()) => return true,
            Err(SendTimeoutError::Timeout(msg)) => {
                if is_droppable && SHUTDOWN_REQUESTED.load(std::sync::atomic::Ordering::Relaxed) {
                    trace!("Processing: playback queue full during shutdown, dropping message");
                    return true;
                }
                pending = msg;
            }
            Err(SendTimeoutError::Disconnected(_)) => return false,
        }
    }
}

/// A config change on its way to the processing thread, with the convolution
/// coefficients it needs already read and transformed.
///
/// The cache travels with the configuration rather than being looked up here,
/// because it is keyed by filter name and is only meaningful next to the config
/// it was built from. Travelling together, the two can never be mismatched.
pub type PipelineConfig = (config::ConfigChange, config::Configuration, ConvCoeffCache);

/// Spawn the processing thread: builds the pipeline, runs the chunk loop, and handles config updates.
pub fn run_processing(
    conf_proc: config::Configuration,
    barrier_proc: Arc<Barrier>,
    tx_pb: AudioSender,
    rx_cap: AudioReceiver,
    rx_pipeconf: crossbeam_channel::Receiver<PipelineConfig>,
    processing_params: Arc<ProcessingParameters>,
) -> thread::JoinHandle<()> {
    thread::Builder::new()
        .name("processing".to_string())
        .spawn(move || {
            processing(
                conf_proc,
                barrier_proc,
                tx_pb,
                rx_cap,
                rx_pipeconf,
                processing_params,
            );
        })
        .expect("can spawn processing thread")
}

fn processing(
    conf_proc: config::Configuration,
    barrier_proc: Arc<Barrier>,
    tx_pb: AudioSender,
    rx_cap: AudioReceiver,
    rx_pipeconf: crossbeam_channel::Receiver<PipelineConfig>,
    processing_params: Arc<ProcessingParameters>,
) {
    let chunksize = conf_proc.devices.chunksize();
    let samplerate = conf_proc.devices.samplerate();
    let multithreaded = conf_proc.devices.multithreaded();
    let nbr_threads = conf_proc.devices.worker_threads();
    let hw_threads = std::thread::available_parallelism()
        .map(|p| p.get())
        .unwrap_or_default();
    if nbr_threads > hw_threads && multithreaded {
        warn!(
            "Requested {nbr_threads} worker threads. For optimal performance, this number should not \
            exceed the available CPU cores, which is {hw_threads}."
        );
    }
    if hw_threads == 1 && multithreaded {
        warn!("This system only has one CPU core, multithreaded processing is not recommended.");
    }
    if nbr_threads == 1 && multithreaded {
        warn!(
            "Requested multithreaded processing with one worker thread. \
                Performance can improve by adding more threads or disabling multithreading."
        );
    }
    processing_params.sync_volumes_to_target();
    // The shared thread pool for this processing session's parallelizable tasks.
    let processing_pool =
        build_processing_threadpool(multithreaded, nbr_threads, chunksize, samplerate);
    // Later changes arrive with their coefficients already transformed, but
    // this first build happens before the barrier and before this thread is
    // promoted, so it can do its own reading.
    // The FileWriter threads live as long as the session, not the pipeline.
    let mut writer_pool = WriterPool::default();
    let mut pipeline = pipeline::Pipeline::from_config_with_writers(
        conf_proc,
        processing_params.clone(),
        processing_pool.clone(),
        &mut ConvCoeffCache::new(),
        &mut writer_pool,
    );
    debug!("build filters, waiting to start processing loop");

    let thread_handle =
        match promote_current_thread_to_real_time(chunksize as u32, samplerate as u32) {
            Ok(h) => {
                debug!("Processing thread has real-time priority.");
                Some(h)
            }
            Err(err) => {
                warn!("Processing thread could not get real time priority, error: {err}");
                None
            }
        };

    barrier_proc.wait();
    // The devices publish their audio workgroup before the barrier.
    audio_workgroup::join_current_thread("Processing");
    if let Some(pool) = &processing_pool {
        // The workers stay in it until they exit with the pool.
        pool.broadcast(|ctx| {
            audio_workgroup::join_current_thread(&format!("Filter worker {}", ctx.index()))
        });
    }
    debug!("Processing loop starts now!");
    loop {
        match rx_cap.recv() {
            Ok(AudioMessage::Audio(mut chunk)) => {
                //trace!("AudioMessage::Audio received");
                chunk = pipeline.process_chunk(chunk);
                // Rate adjust refers the playback levels to this time, see `LatencyReference`.
                chunk.sent = Instant::now();
                let msg = AudioMessage::Audio(chunk);
                if !forward_to_playback(&tx_pb, msg) {
                    info!("Playback thread has already stopped.");
                    break;
                }
            }
            Ok(AudioMessage::EndOfStream) => {
                trace!("AudioMessage::EndOfStream received");
                let msg = AudioMessage::EndOfStream;
                if !forward_to_playback(&tx_pb, msg) {
                    info!("Playback thread has already stopped.");
                }
                break;
            }
            Ok(AudioMessage::Pause) => {
                trace!("AudioMessage::Pause received");
                // Audio is not flowing, so volume changes made from now until playback
                // resumes must be applied without ramping.
                processing_params.bump_pause_count();
                let msg = AudioMessage::Pause;
                if !forward_to_playback(&tx_pb, msg) {
                    info!("Playback thread has already stopped.");
                    break;
                }
            }
            Err(err) => {
                if SHUTDOWN_REQUESTED.load(std::sync::atomic::Ordering::Relaxed) {
                    debug!("Capture channel closed during shutdown.");
                } else {
                    error!("Message channel error: {err}");
                    let msg = AudioMessage::EndOfStream;
                    if !forward_to_playback(&tx_pb, msg) {
                        info!("Playback thread has already stopped.");
                    }
                }
                break;
            }
        }
        if let Ok((diff, new_config, mut coeff_cache)) = rx_pipeconf.try_recv() {
            trace!("Message received on config channel");
            match diff {
                config::ConfigChange::Pipeline | config::ConfigChange::MixerParameters => {
                    debug!("Rebuilding pipeline.");
                    processing_params.sync_volumes_to_target();
                    let new_pipeline = pipeline::Pipeline::from_config_with_writers(
                        new_config,
                        processing_params.clone(),
                        processing_pool.clone(),
                        &mut coeff_cache,
                        &mut writer_pool,
                    );
                    pipeline = new_pipeline;
                    writer_pool.sweep();
                }
                config::ConfigChange::FilterParameters {
                    filters,
                    processors,
                } => {
                    debug!("Updating parameters of filters: {filters:?}.");
                    pipeline.update_parameters(new_config, &filters, &processors, &mut coeff_cache);
                }
                config::ConfigChange::Devices => {
                    let msg = AudioMessage::EndOfStream;
                    let _ = forward_to_playback(&tx_pb, msg);
                    break;
                }
                _ => {}
            };
        };
    }
    processing_params.set_processing_load(0.0);
    processing_params.set_resampler_load(0.0);
    audio_workgroup::leave_current_thread();
    if let Some(h) = thread_handle {
        match demote_current_thread_from_real_time(h) {
            Ok(_) => {
                debug!("Processing thread returned to normal priority.")
            }
            Err(_) => {
                warn!("Could not bring the processing thread back to normal priority.")
            }
        };
    }
    // Waiting for the writers to empty their queues is fine at normal priority.
    drop(pipeline);
    writer_pool.join();
}

/// Build the shared processing thread pool. It's used for parallel filter processing.
///
/// When `multithreaded` is false, or the pool fails to build, you get None.
///
/// Workers are promoted to real-time priority as they start.
pub fn build_processing_threadpool(
    multithreaded: bool,
    worker_threads: usize,
    chunksize: usize,
    samplerate: usize,
) -> Option<Arc<rayon::ThreadPool>> {
    if !multithreaded {
        return None;
    }
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(worker_threads)
        .thread_name(|i| format!("process-wrk-{i}"))
        .start_handler(move |idx| {
            match promote_current_thread_to_real_time(chunksize as u32, samplerate as u32) {
                Ok(_) => debug!("Filter worker thread {idx} has real-time priority."),
                Err(err) => warn!(
                    "Filter worker thread {idx} could not get real time priority, error: {err}"
                ),
            }
        })
        .build();
    match pool {
        Ok(pool) => Some(Arc::new(pool)),
        Err(err) => {
            warn!("Failed to build filter thread pool, running single-threaded. Error: {err}");
            None
        }
    }
}
