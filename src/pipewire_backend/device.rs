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

use crate::ToF32;
use crate::utils::ringbuffer::{
    BacklogTrimmer, PlaybackDrain, RingBufferFeeder, fill_playback_output_from_ringbuffer,
    on_playback_restart, priming_frames,
};
use crate::utils::rt_priority::{
    demote_current_thread_from_real_time, promote_current_thread_to_real_time,
};
use pipewire as pw;
use pw::spa::param::audio::AudioFormat;
use pw::spa::utils::Direction;
use pw::spa::utils::Id;
use pw::stream::StreamFlags;

// Re-import the properties macro
use pipewire::properties::properties;

use crate::audiochunk::ChunkStats;
use crate::audiodevice::*;
use crate::config;
use crate::config::BinarySampleFormat;
use crate::utils::capture_command::{CommandOutcome, handle_capture_command, send_capture_done};
use crate::utils::conversions::{buffer_to_chunk_rawbytes, chunk_to_buffer_rawbytes};
use crate::utils::countertimer;
use crate::utils::rate_controller::RateAdjustReporter;
use crate::utils::resampling::{ChunkResampler, new_resampler, resampler_is_async};
use parking_lot::{Mutex, RwLock, RwLockUpgradableReadGuard};
use ringbuf::{HeapRb, traits::*};
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::Duration;

use crate::CommandMessage;
use crate::ProcessingParameters;
use crate::ProcessingState;
use crate::Res;
use crate::StatusMessage;
use crate::{CaptureStatus, PlaybackStatus};

/// Thread-safe handle to quit a PipeWire MainLoop from any thread.
/// PipeWire's pw_main_loop_quit() is documented as thread-safe:
/// "This function can be safely called from another thread."
struct MainLoopQuitter {
    raw: usize,
}

// SAFETY: pw_main_loop_quit() is thread-safe according to PipeWire documentation
unsafe impl Send for MainLoopQuitter {}
unsafe impl Sync for MainLoopQuitter {}

impl Clone for MainLoopQuitter {
    fn clone(&self) -> Self {
        Self { raw: self.raw }
    }
}

impl MainLoopQuitter {
    fn new(mainloop: &pw::main_loop::MainLoop) -> Self {
        Self {
            raw: mainloop.as_raw_ptr() as usize,
        }
    }

    fn quit(&self) {
        unsafe {
            pw::sys::pw_main_loop_quit(self.raw as *mut pw::sys::pw_main_loop);
        }
    }
}

/// Add the properties that make PipeWire connect a stream to the node given as `autoconnect_to`.
fn insert_autoconnect_props(props: &mut pw::properties::PropertiesBox, target: &str) {
    props.insert(*pw::keys::TARGET_OBJECT, target);
    // Leave the node unconnected when the target cannot be found, instead of falling back to
    // the default device, and connect it later if the target shows up.
    // Neither key exists in pw::keys.
    props.insert("node.dont-fallback", "true");
    props.insert("node.linger", "true");
}

#[derive(Debug)]
pub struct PipeWireError {
    desc: String,
}

impl std::fmt::Display for PipeWireError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.desc)
    }
}

impl std::error::Error for PipeWireError {
    fn description(&self) -> &str {
        &self.desc
    }
}

impl PipeWireError {
    pub fn new(desc: &str) -> Self {
        PipeWireError {
            desc: format!("PipeWire error: {}", desc),
        }
    }
}

/// PipeWire playback device
pub struct PipeWirePlaybackDevice {
    pub node_name: Option<String>,
    pub node_description: Option<String>,
    pub node_group_name: Option<String>,
    pub autoconnect_to: Option<String>,
    pub samplerate: usize,
    pub chunksize: usize,
    pub channels: usize,
    pub target_level: usize,
    pub adjust_period: f32,
    pub enable_rate_adjust: bool,
    /// Drop the backlog that arrives after a restart, see `BacklogTrimmer`.
    pub trim_backlog: bool,
}

/// PipeWire capture device
pub struct PipeWireCaptureDevice {
    pub node_name: Option<String>,
    pub node_description: Option<String>,
    pub node_group_name: Option<String>,
    pub autoconnect_to: Option<String>,
    pub loopback: bool,
    pub samplerate: usize,
    pub resampler_config: Option<config::Resampler>,
    pub capture_samplerate: usize,
    pub chunksize: usize,
    pub channels: usize,
    pub silence_threshold: f64,
    pub silence_timeout: f64,
    pub rate_measure_interval: f32,
}

/// Build audio format POD for stream parameters
/// Always uses F32LE format since PipeWire uses F32 internally
fn build_audio_params(samplerate: u32, channels: u32) -> Vec<u8> {
    let mut buffer = Vec::with_capacity(1024);
    let _pod = pw::spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(&mut buffer),
        &pw::spa::pod::Value::Object(pw::spa::pod::Object {
            type_: pw::spa::sys::SPA_TYPE_OBJECT_Format,
            id: pw::spa::sys::SPA_PARAM_EnumFormat,
            properties: vec![
                pw::spa::pod::Property {
                    key: pw::spa::sys::SPA_FORMAT_mediaType,
                    flags: pw::spa::pod::PropertyFlags::empty(),
                    value: pw::spa::pod::Value::Id(Id(pw::spa::sys::SPA_MEDIA_TYPE_audio)),
                },
                pw::spa::pod::Property {
                    key: pw::spa::sys::SPA_FORMAT_mediaSubtype,
                    flags: pw::spa::pod::PropertyFlags::empty(),
                    value: pw::spa::pod::Value::Id(Id(pw::spa::sys::SPA_MEDIA_SUBTYPE_raw)),
                },
                pw::spa::pod::Property {
                    key: pw::spa::sys::SPA_FORMAT_AUDIO_format,
                    flags: pw::spa::pod::PropertyFlags::empty(),
                    value: pw::spa::pod::Value::Id(Id(AudioFormat::F32LE.as_raw())),
                },
                pw::spa::pod::Property {
                    key: pw::spa::sys::SPA_FORMAT_AUDIO_rate,
                    flags: pw::spa::pod::PropertyFlags::empty(),
                    value: pw::spa::pod::Value::Int(samplerate as i32),
                },
                pw::spa::pod::Property {
                    key: pw::spa::sys::SPA_FORMAT_AUDIO_channels,
                    flags: pw::spa::pod::PropertyFlags::empty(),
                    value: pw::spa::pod::Value::Int(channels as i32),
                },
            ],
        }),
    );
    buffer
}

fn pipewire_min_ringbuffer_frames(samplerate: usize) -> usize {
    (samplerate * 25).div_ceil(1000)
}

fn pipewire_playback_ringbuffer_frames(
    samplerate: usize,
    chunksize: usize,
    target_level: usize,
) -> usize {
    // We do not know the actual PipeWire quantum here, so this is a dedicated
    // guess based on the configured chunksize. Keep the ringbuffer at least
    // 25 ms long so it can absorb larger-than-expected callback quanta.
    let playback_prefill_frames = target_level.max(3 * chunksize);
    let ringbuffer_frames = playback_prefill_frames + 4 * chunksize;
    ringbuffer_frames.max(pipewire_min_ringbuffer_frames(samplerate))
}

fn pipewire_capture_ringbuffer_frames(samplerate: usize, chunksize: usize) -> usize {
    // We do not know the actual PipeWire quantum here, so this is a dedicated
    // guess based on the configured chunksize. Keep the ringbuffer at least
    // 25 ms long so it can absorb larger-than-expected callback quanta.
    (4 * chunksize).max(pipewire_min_ringbuffer_frames(samplerate))
}

fn pipewire_quantum_frames(bytes: usize, stride: usize) -> Option<usize> {
    if stride == 0 {
        return None;
    }
    let aligned_bytes = bytes - (bytes % stride);
    if aligned_bytes == 0 {
        None
    } else {
        Some(aligned_bytes / stride)
    }
}

fn pipewire_logged_quantum(frames_bytes: &[usize], stride: usize) -> Option<(usize, usize)> {
    frames_bytes
        .iter()
        .find_map(|bytes| pipewire_quantum_frames(*bytes, stride).map(|frames| (frames, *bytes)))
}

fn pipewire_playback_callback_bytes(
    requested_bytes: usize,
    max_bytes: usize,
    stride: usize,
    chunksize: usize,
) -> usize {
    let fallback_bytes = chunksize * stride;
    let bytes = if requested_bytes == 0 || requested_bytes > max_bytes {
        fallback_bytes.min(max_bytes)
    } else {
        requested_bytes
    };
    bytes - (bytes % stride)
}

/// Start a playback thread listening for AudioMessages via a channel.
impl PlaybackDevice for PipeWirePlaybackDevice {
    fn start(
        &mut self,
        channel: AudioReceiver,
        barrier: Arc<Barrier>,
        status_channel: crossbeam_channel::Sender<StatusMessage>,
        playback_status: Arc<RwLock<PlaybackStatus>>,
        processing_params: Arc<ProcessingParameters>,
    ) -> Res<Box<thread::JoinHandle<()>>> {
        let node_name = self
            .node_name
            .clone()
            .unwrap_or("camilladsp-playback".to_string());
        let node_description = self
            .node_description
            .clone()
            .unwrap_or("CamillaDSP Playback".to_string());
        let node_group_name = self
            .node_group_name
            .clone()
            .unwrap_or("camilladsp".to_string());
        let autoconnect_to = self.autoconnect_to.clone();
        let samplerate = self.samplerate;
        let chunksize = self.chunksize;
        let channels = self.channels;
        let binary_format = BinarySampleFormat::F32_LE;
        let store_bytes_per_sample = binary_format.bytes_per_sample();

        let target_level = if self.target_level > 0 {
            self.target_level
        } else {
            self.chunksize
        };
        let adjust_period = self.adjust_period;
        let adjust = self.adjust_period > 0.0 && self.enable_rate_adjust;
        let trim_backlog = self.trim_backlog;

        let handle = thread::Builder::new()
            .name("PipeWirePlayback".to_string())
            .spawn(move || {
                // Initialize PipeWire
                pw::init();

                let mainloop = match pw::main_loop::MainLoopBox::new(None) {
                    Ok(ml) => ml,
                    Err(e) => {
                        let msg = format!("Failed to create PipeWire main loop: {:?}", e);
                        error!("{}", msg);
                        status_channel
                            .send(StatusMessage::PlaybackError(msg))
                            .unwrap_or(());
                        barrier.wait();
                        return;
                    }
                };

                let context = match pw::context::ContextBox::new(mainloop.loop_(), None) {
                    Ok(ctx) => ctx,
                    Err(e) => {
                        let msg = format!("Failed to create PipeWire context: {:?}", e);
                        error!("{}", msg);
                        status_channel
                            .send(StatusMessage::PlaybackError(msg))
                            .unwrap_or(());
                        barrier.wait();
                        return;
                    }
                };

                let core = match context.connect(None) {
                    Ok(c) => c,
                    Err(e) => {
                        let msg = format!("Failed to connect to PipeWire: {:?}", e);
                        error!("{}", msg);
                        status_channel
                            .send(StatusMessage::PlaybackError(msg))
                            .unwrap_or(());
                        barrier.wait();
                        return;
                    }
                };

                // Node properties for WirePlumber matching
                // NODE_LATENCY requests PipeWire to use a quantum matching our chunksize
                // NODE_RATE requests our sample rate as the graph rate. PipeWire only
                // switches to it if it is in clock.allowed-rates.
                let latency_str = format!("{}/{}", chunksize, samplerate);
                let rate_str = format!("1/{}", samplerate);
                let mut props = properties! {
                    *pw::keys::MEDIA_TYPE => "Audio",
                    *pw::keys::MEDIA_CATEGORY => "Playback",
                    *pw::keys::MEDIA_ROLE => "DSP",
                    *pw::keys::APP_NAME => "CamillaDSP",
                    *pw::keys::NODE_NAME => node_name,
                    *pw::keys::NODE_DESCRIPTION => node_description,
                    *pw::keys::NODE_LATENCY => latency_str,
                    *pw::keys::NODE_RATE => rate_str,
                    *pw::keys::NODE_GROUP => node_group_name,
                };
                if let Some(ref target) = autoconnect_to {
                    insert_autoconnect_props(&mut props, target);
                }

                let stream = match pw::stream::StreamBox::new(&core, "CamillaDSP-Playback", props) {
                    Ok(s) => s,
                    Err(e) => {
                        let msg = format!("Failed to create PipeWire stream: {:?}", e);
                        error!("{}", msg);
                        status_channel
                            .send(StatusMessage::PlaybackError(msg))
                            .unwrap_or(());
                        barrier.wait();
                        return;
                    }
                };

                // Shared state for callbacks
                // Use DeviceBufferEstimator to track buffer level with time-based interpolation
                let buffer_fill = Arc::new(Mutex::new(countertimer::DeviceBufferEstimator::new(
                    samplerate, chunksize,
                )));
                let buffer_fill_clone = buffer_fill.clone();

                // Ring buffer for lock-free, allocation-free audio data transfer
                // The producer (receiver thread) pushes raw bytes, consumer (callback) pops them
                let ring_size = pipewire_playback_ringbuffer_frames(
                    samplerate,
                    chunksize,
                    target_level,
                )
                    * channels
                    * store_bytes_per_sample;
                let ringbuffer = HeapRb::<u8>::new(ring_size);
                let (mut rb_producer, rb_consumer) = ringbuffer.split();
                let rb_consumer = Rc::new(RefCell::new(rb_consumer));

                // Set up stream listener
                let rb_consumer_clone = rb_consumer.clone();
                let mut logged_playback_quantum = false;
                let mut running = false;
                let mut interrupted = false;
                // Frames of silence still to be played before the data, after a start.
                let mut silence_owed = 0usize;
                // Set by the callback every time playback starts or restarts.
                let playback_restarted = Arc::new(AtomicBool::new(false));
                let playback_restarted_cb = playback_restarted.clone();
                // At the end of a stream, the callback plays out the ring buffer and then asks
                // PipeWire to drain the stream, which reports back with the drained event.
                let drain = PlaybackDrain::new();
                let drain_cb = drain.clone();
                let drain_event = drain.clone();
                let mut drain_requested = false;
                let _listener = stream
                    .add_local_listener_with_user_data(())
                    .state_changed(move |_, _, old, new| {
                        debug!("PipeWire playback stream state: {:?} -> {:?}", old, new);
                    })
                    .drained(move |_, _| {
                        debug!("PipeWire playback stream drained");
                        drain_event.finish();
                    })
                    .process(move |stream, _| {
                        // Get buffer from PipeWire
                        let mut pw_buffer = match stream.dequeue_buffer() {
                            Some(b) => b,
                            None => {
                                trace!("PipeWire playback: no buffer available");
                                return;
                            }
                        };

                        let datas = pw_buffer.datas_mut();
                        if datas.is_empty() {
                            xtrace!("PW playback callback with empty data");
                            return;
                        }

                        let data = &mut datas[0];
                        let stride = channels * store_bytes_per_sample;

                        let requested_bytes = data.chunk().size() as usize;

                        // Get output slice - data() returns the mapped buffer capacity,
                        // not necessarily the amount due for this callback.
                        let out_slice = match data.data() {
                            Some(s) => s,
                            None => {
                                warn!("PipeWire playback: no data pointer in buffer, skipping callback");
                                return;
                            }
                        };
                        let max_bytes = out_slice.len();
                        let callback_bytes = pipewire_playback_callback_bytes(
                            requested_bytes,
                            max_bytes,
                            stride,
                            chunksize,
                        );
                        if !logged_playback_quantum
                            && let Some((quantum_frames, quantum_bytes)) =
                                pipewire_logged_quantum(&[requested_bytes, callback_bytes, max_bytes], stride)
                        {
                            debug!(
                                "PipeWire playback callback quantum is {} frames ({} bytes)",
                                quantum_frames, quantum_bytes
                            );
                            logged_playback_quantum = true;
                        }
                        xtrace!(
                            "PW playback callback with {} bytes due (chunk {} / max {})",
                            callback_bytes,
                            requested_bytes,
                            max_bytes
                        );

                        // Pop bytes from ring buffer directly into output - no allocations!
                        let mut consumer = rb_consumer_clone.borrow_mut();

                        if !running && consumer.occupied_len() >= stride {
                            running = true;
                            if interrupted {
                                info!("Restarting playback after buffer underrun.");
                                interrupted = false;
                            }
                            // The level is measured before the callback takes its frames, so
                            // everything queued counts.
                            silence_owed =
                                priming_frames(target_level, consumer.occupied_len() / stride);
                            debug!("Inserting {silence_owed} silent frames to reach target delay.");
                            // Data held up before the device may arrive on top of the silence,
                            // let the playback thread drop it.
                            playback_restarted_cb.store(true, Ordering::Release);
                        }
                        // The silence still owed counts towards the level.
                        let owed_at_start = silence_owed;
                        let silence_bytes = (silence_owed * stride).min(callback_bytes);
                        silence_owed -= silence_bytes / stride;
                        out_slice[..silence_bytes].fill(0);

                        // Fill output from ring buffer, then zero any missing tail (underrun handling)
                        let (available_bytes, bytes_from_rb) = fill_playback_output_from_ringbuffer(
                            &mut *consumer,
                            &mut out_slice[silence_bytes..callback_bytes],
                        );

                        // After the end of the stream, running out is not an underrun.
                        let draining = drain_cb.is_draining();
                        if bytes_from_rb < callback_bytes - silence_bytes && !draining {
                            if running {
                                warn!("Playback interrupted, no data available.");
                                running = false;
                                interrupted = true;
                            }
                            trace!(
                                "PipeWire playback: underrun, had {} of {} bytes, {} available",
                                bytes_from_rb, callback_bytes - silence_bytes, available_bytes
                            );
                        }

                        // CRITICAL: Tell PipeWire how much data we wrote
                        // For output streams, we must set chunk offset, size, and stride
                        let chunk = data.chunk_mut();
                        *chunk.offset_mut() = 0;
                        *chunk.size_mut() = callback_bytes as u32;
                        *chunk.stride_mut() = stride as i32;

                        // Update buffer level estimator
                        if let Some(mut estimator) = buffer_fill_clone.try_lock() {
                            estimator.add(available_bytes / stride + owed_at_start);
                        }

                        if draining {
                            drain_cb.tick();
                            if !drain_requested && consumer.occupied_len() == 0 && silence_owed == 0 {
                                drain_requested = true;
                                // Queue the buffer with the last frames before the drain starts.
                                drop(consumer);
                                drop(pw_buffer);
                                if let Err(err) = stream.flush(true) {
                                    warn!("PipeWire playback: unable to drain the stream: {err:?}");
                                    drain_cb.finish();
                                }
                            }
                        }
                    })
                    .register();

                // Build format params with channel count and sample rate (F32LE format)
                let params_buffer = build_audio_params(samplerate as u32, channels as u32);

                // Convert the buffer to a Pod reference
                let pod = pw::spa::pod::Pod::from_bytes(&params_buffer)
                    .expect("Failed to create Pod from params buffer");

                // Connect stream - set AUTOCONNECT flag if autoconnect_to is set
                let mut flags = StreamFlags::RT_PROCESS | StreamFlags::MAP_BUFFERS;
                if autoconnect_to.is_some() {
                    flags |= StreamFlags::AUTOCONNECT;
                }

                match stream.connect(
                    Direction::Output,
                    None,
                    flags,
                    &mut [pod],
                ) {
                    Ok(_) => {
                        debug!("PipeWire playback stream connected");
                    }
                    Err(e) => {
                        let msg = format!("Failed to connect PipeWire stream: {:?}", e);
                        error!("{}", msg);
                        status_channel
                            .send(StatusMessage::PlaybackError(msg))
                            .unwrap_or(());
                        barrier.wait();
                        return;
                    }
                }

                // Signal ready
                match status_channel.send(StatusMessage::PlaybackReady) {
                    Ok(()) => {}
                    Err(_err) => {}
                }
                barrier.wait();

                let thread_handle = match promote_current_thread_to_real_time(
                    chunksize as u32,
                    samplerate as u32,
                ) {
                    Ok(h) => {
                        debug!("Playback inner thread has real-time priority.");
                        Some(h)
                    }
                    Err(err) => {
                        warn!(
                            "Playback inner thread could not get real time priority, error: {err}."
                        );
                        None
                    }
                };
                debug!("Starting PipeWire playback loop");

                // Spawn a thread to receive AudioMessages and send to PipeWire thread
                let status_channel_clone = status_channel.clone();
                let playback_status_clone = playback_status.clone();
                let quitter = MainLoopQuitter::new(&mainloop);
                let stride = channels * store_bytes_per_sample;
                // The process callback stops once the drain is requested, so this covers the
                // time PipeWire takes to drain the stream, a few quanta.
                let drain_timeout = Duration::from_secs_f64(4.0 * chunksize as f64 / samplerate as f64)
                    + Duration::from_millis(200);
                let drain_params = processing_params.clone();
                // Buffer level monitoring parameters (similar to other backends)
                let receiver_handle = thread::spawn(move || {
                    let thread_handle = match promote_current_thread_to_real_time(
                        chunksize as u32,
                        samplerate as u32,
                    ) {
                        Ok(h) => {
                            debug!("Playback outer thread has real-time priority.");
                            Some(h)
                        }
                        Err(err) => {
                            warn!(
                                "Playback outer thread could not get real time priority, error: {err}."
                            );
                            None
                        }
                    };
                    let mut chunk_stats = ChunkStats {
                        rms: vec![0.0; channels],
                        peak: vec![0.0; channels],
                    };
                    let mut rms_values = Vec::new();
                    let mut peak_values = Vec::new();
                    let clipped_counter = playback_status_clone.read().clipped_samples.clone();
                    // Pre-allocate conversion buffer to avoid repeated allocations
                    let mut raw_buffer = vec![0u8; chunksize * stride];
                    let mut rate_reporter = RateAdjustReporter::new(
                        samplerate,
                        adjust_period,
                        target_level,
                        adjust,
                        processing_params,
                    );
                    let mut backlog_trimmer =
                        BacklogTrimmer::new(trim_backlog, target_level, chunksize, samplerate);
                    let mut conversion_result;

                    let mut feeder = RingBufferFeeder::new(chunksize, samplerate);
                    loop {
                        match channel.recv() {
                            Ok(AudioMessage::Audio(chunk)) => {
                                if playback_restarted.swap(false, Ordering::AcqRel) {
                                    on_playback_restart(&mut backlog_trimmer, &mut rate_reporter);
                                }
                                let estimate = buffer_fill.try_lock().map(|b| b.checked_estimate());
                                let latency = chunk.capture_to_send();
                                let queued_frames = channel.len() * chunksize;
                                let level = match estimate {
                                    Some(countertimer::BufferEstimate::Level(frames)) => Some(frames + queued_frames),
                                    _ => None,
                                };
                                if backlog_trimmer.drop_chunk(level) {
                                    // The levels measured with the backlog in place would push
                                    // rate adjust the wrong way.
                                    rate_reporter.interrupt();
                                    continue;
                                }
                                if let Some(speed) = rate_reporter.update_from_estimate(estimate, queued_frames, latency, &playback_status) {
                                    status_channel.send(StatusMessage::SetSpeed(speed)).unwrap_or(());
                                }
                                chunk.update_stats(&mut chunk_stats);
                                crate::push_playback_audio_buffer(&playback_status_clone, &chunk);
                                conversion_result = chunk_to_buffer_rawbytes(
                                    chunk,
                                    &mut raw_buffer,
                                    &binary_format,
                                );
                                crate::update_playback_signal_status(
                                    &playback_status_clone,
                                    &chunk_stats,
                                    &mut rms_values,
                                    &mut peak_values,
                                    conversion_result.1,
                                    &clipped_counter,
                                );

                                feeder.push(&mut rb_producer, &raw_buffer[..conversion_result.0]);
                            }
                            Ok(AudioMessage::Pause) => {
                                trace!("Pause message received");
                                rate_reporter.interrupt();
                            }
                            Ok(AudioMessage::EndOfStream) => {
                                // Stopping the stream right away would cut off what is queued.
                                drain.end_of_stream();
                                drain.wait(drain_timeout, &drain_params.playback_drain_cancelled);
                                status_channel_clone
                                    .send(StatusMessage::PlaybackDone)
                                    .unwrap_or(());
                                break;
                            }
                            Err(err) => {
                                error!("Message channel error: {}", err);
                                status_channel_clone
                                    .send(StatusMessage::PlaybackError(err.to_string()))
                                    .unwrap_or(());
                                break;
                            }
                        }
                    }
                    if let Some(h) = thread_handle {
                        match demote_current_thread_from_real_time(h) {
                            Ok(_) => {
                                debug!("Playback outer thread returned to normal priority.")
                            }
                            Err(_) => {
                                warn!(
                                    "Could not bring the outer playback thread back to normal priority."
                                )
                            }
                        };
                    }
                    // Signal mainloop to quit - pw_main_loop_quit is thread-safe
                    quitter.quit();
                });

                // Run PipeWire main loop
                mainloop.run();

                // Wait for receiver thread
                let _ = receiver_handle.join();
                if let Some(h) = thread_handle {
                    match demote_current_thread_from_real_time(h) {
                        Ok(_) => debug!("Playback inner thread returned to normal priority."),
                        Err(_) => {
                            warn!(
                                "Could not bring the inner playback thread back to normal priority."
                            )
                        }
                    };
                }
            })
            .unwrap();
        Ok(Box::new(handle))
    }
}

fn nbr_capture_bytes(
    resampler: &Option<ChunkResampler>,
    capture_bytes: usize,
    channels: usize,
    store_bytes_per_sample: usize,
) -> usize {
    if let Some(resampl) = &resampler {
        resampl.resampler.input_frames_next() * channels * store_bytes_per_sample
    } else {
        capture_bytes
    }
}

/// Start a capture thread providing AudioMessages via a channel
impl CaptureDevice for PipeWireCaptureDevice {
    fn start(
        &mut self,
        channel: AudioSender,
        barrier: Arc<Barrier>,
        status_channel: crossbeam_channel::Sender<StatusMessage>,
        command_channel: crossbeam_channel::Receiver<CommandMessage>,
        capture_status: Arc<RwLock<CaptureStatus>>,
        processing_params: Arc<ProcessingParameters>,
    ) -> Res<Box<thread::JoinHandle<()>>> {
        let node_name = self
            .node_name
            .clone()
            .unwrap_or("camilladsp-capture".to_string());
        let node_description = self
            .node_description
            .clone()
            .unwrap_or("CamillaDSP Capture".to_string());
        let node_group_name = self
            .node_group_name
            .clone()
            .unwrap_or("camilladsp".to_string());
        let autoconnect_to = self.autoconnect_to.clone();
        let loopback = self.loopback;
        let samplerate = self.samplerate;
        let capture_samplerate = self.capture_samplerate;
        let chunksize = self.chunksize;
        let channels = self.channels;
        let binary_format = BinarySampleFormat::F32_LE;
        let store_bytes_per_sample = binary_format.bytes_per_sample();
        let resampler_config = self.resampler_config;
        let async_src = resampler_is_async(&resampler_config);
        let silence_timeout = self.silence_timeout;
        let silence_threshold = self.silence_threshold;
        let rate_measure_interval_ms = (1000.0 * self.rate_measure_interval) as u64;

        let handle = thread::Builder::new()
            .name("PipeWireCapture".to_string())
            .spawn(move || {
                // Initialize PipeWire
                pw::init();

                let mainloop = match pw::main_loop::MainLoopBox::new(None) {
                    Ok(ml) => ml,
                    Err(e) => {
                        let msg = format!("Failed to create PipeWire main loop: {:?}", e);
                        error!("{}", msg);
                        status_channel
                            .send(StatusMessage::CaptureError(msg))
                            .unwrap_or(());
                        barrier.wait();
                        return;
                    }
                };

                let context = match pw::context::ContextBox::new(mainloop.loop_(), None) {
                    Ok(ctx) => ctx,
                    Err(e) => {
                        let msg = format!("Failed to create PipeWire context: {:?}", e);
                        error!("{}", msg);
                        status_channel
                            .send(StatusMessage::CaptureError(msg))
                            .unwrap_or(());
                        barrier.wait();
                        return;
                    }
                };

                let core = match context.connect(None) {
                    Ok(c) => c,
                    Err(e) => {
                        let msg = format!("Failed to connect to PipeWire: {:?}", e);
                        error!("{}", msg);
                        status_channel
                            .send(StatusMessage::CaptureError(msg))
                            .unwrap_or(());
                        barrier.wait();
                        return;
                    }
                };

                // Node properties for WirePlumber matching
                // NODE_LATENCY requests PipeWire to use a quantum matching our chunksize
                // NODE_RATE requests our sample rate as the graph rate. PipeWire only
                // switches to it if it is in clock.allowed-rates.
                let latency_str = format!("{}/{}", chunksize, capture_samplerate);
                let rate_str = format!("1/{}", capture_samplerate);
                let mut props = properties! {
                    *pw::keys::MEDIA_TYPE => "Audio",
                    *pw::keys::MEDIA_CATEGORY => "Capture",
                    *pw::keys::MEDIA_ROLE => "DSP",
                    *pw::keys::APP_NAME => "CamillaDSP",
                    *pw::keys::NODE_NAME => node_name,
                    *pw::keys::NODE_DESCRIPTION => node_description,
                    *pw::keys::NODE_LATENCY => latency_str,
                    *pw::keys::NODE_RATE => rate_str,
                    *pw::keys::NODE_GROUP => node_group_name,
                };
                if loopback {
                    // Capture from the monitor of a sink instead of from a source.
                    // WirePlumber only considers sources when it resolves a target by name,
                    // so this is also what makes a sink name match at all.
                    props.insert(*pw::keys::STREAM_CAPTURE_SINK, "true");
                }
                if let Some(ref target) = autoconnect_to {
                    insert_autoconnect_props(&mut props, target);
                }

                let stream = match pw::stream::StreamBox::new(&core, "CamillaDSP-Capture", props) {
                    Ok(s) => s,
                    Err(e) => {
                        let msg = format!("Failed to create PipeWire stream: {:?}", e);
                        error!("{}", msg);
                        status_channel
                            .send(StatusMessage::CaptureError(msg))
                            .unwrap_or(());
                        barrier.wait();
                        return;
                    }
                };

                // Ring buffer for lock-free, allocation-free capture data transfer
                let ring_size = pipewire_capture_ringbuffer_frames(capture_samplerate, chunksize)
                    * channels
                    * store_bytes_per_sample;
                let ringbuffer = HeapRb::<u8>::new(ring_size);
                let (rb_producer, mut rb_consumer) = ringbuffer.split();
                let rb_producer = Rc::new(RefCell::new(rb_producer));

                // Notification channel to wake up processing thread when data is available
                let (notify_tx, notify_rx) = crate::utils::rt_channel::bounded::<()>(1);

                let exit_flag = Arc::new(AtomicBool::new(false));
                let exit_flag_clone = exit_flag.clone();
                let callback_quitter = MainLoopQuitter::new(&mainloop);

                // Set up stream listener for capture
                let rb_producer_clone = rb_producer.clone();
                let notify_tx_clone = notify_tx.clone();
                let mut logged_capture_quantum = false;
                let mut ring_full = false;
                let _listener = stream
                    .add_local_listener_with_user_data(())
                    .state_changed(move |_, _, old, new| {
                        debug!("PipeWire capture stream state: {:?} -> {:?}", old, new);
                    })
                    .process(move |stream, _| {
                        if exit_flag_clone.load(Ordering::Relaxed) {
                            callback_quitter.quit();
                            return;
                        }

                        // Get buffer from PipeWire
                        let mut pw_buffer = match stream.dequeue_buffer() {
                            Some(b) => b,
                            None => {
                                warn!("PipeWire capture: no buffer available");
                                return;
                            }
                        };

                        let datas = pw_buffer.datas_mut();
                        if datas.is_empty() {
                            return;
                        }

                        let data = &mut datas[0];
                        let stride = channels * store_bytes_per_sample;
                        let chunk_data = data.chunk();
                        let offset = chunk_data.offset() as usize;
                        let size = chunk_data.size() as usize;
                        let available_bytes = data.data().map(|slice| slice.len()).unwrap_or_default();
                        if !logged_capture_quantum
                            && let Some((quantum_frames, quantum_bytes)) =
                                pipewire_logged_quantum(&[size, available_bytes], stride)
                        {
                            debug!(
                                "PipeWire capture callback quantum is {} frames ({} bytes)",
                                quantum_frames, quantum_bytes
                            );
                            logged_capture_quantum = true;
                        }
                        xtrace!("PW capture callback with data size {} bytes", size);

                        if size == 0 {
                            return;
                        }

                        // Get input data slice
                        let in_slice = match data.data() {
                            Some(s) => &s[offset..offset + size],
                            None => return,
                        };

                        // Push directly to ring buffer - no allocation!
                        let mut producer = rb_producer_clone.borrow_mut();
                        let pushed = producer.push_slice(in_slice);
                        if pushed < size {
                            if !ring_full {
                                warn!("Capture ring buffer is full, dropping samples");
                                ring_full = true;
                            }
                            trace!(
                                "Capture ring buffer is full, dropped {} out of {} bytes",
                                size - pushed,
                                size
                            );
                        } else {
                            ring_full = false;
                        }

                        // Notify processing thread that data is available
                        let _ = notify_tx_clone.try_send(());
                    })
                    .register();

                // Build format params with channel count and sample rate (F32LE format)
                let params_buffer = build_audio_params(
                    capture_samplerate as u32,
                    channels as u32,
                );

                // Convert the buffer to a Pod reference
                let pod = pw::spa::pod::Pod::from_bytes(&params_buffer)
                    .expect("Failed to create Pod from params buffer");

                // Connect stream - set AUTOCONNECT flag if autoconnect_to is set
                let mut flags = StreamFlags::RT_PROCESS | StreamFlags::MAP_BUFFERS;
                if autoconnect_to.is_some() {
                    flags |= StreamFlags::AUTOCONNECT;
                }

                match stream.connect(
                    Direction::Input,
                    None,
                    flags,
                    &mut [pod],
                ) {
                    Ok(_) => {
                        debug!("PipeWire capture stream connected");
                    }
                    Err(e) => {
                        let msg = format!("Failed to connect PipeWire capture stream: {:?}", e);
                        error!("{}", msg);
                        status_channel
                            .send(StatusMessage::CaptureError(msg))
                            .unwrap_or(());
                        barrier.wait();
                        return;
                    }
                }

                // Signal ready
                match status_channel.send(StatusMessage::CaptureReady) {
                    Ok(()) => {}
                    Err(_err) => {}
                }


                barrier.wait();

                let thread_handle = match promote_current_thread_to_real_time(
                    chunksize as u32,
                    capture_samplerate as u32,
                ) {
                    Ok(h) => {
                        debug!("Capture inner thread has real-time priority.");
                        Some(h)
                    }
                    Err(err) => {
                        warn!(
                            "Capture inner thread could not get real time priority, error: {err}."
                        );
                        None
                    }
                };
                debug!("Starting PipeWire capture loop");

                // Initialize resampler
                let mut resampler = new_resampler(
                    &resampler_config,
                    channels,
                    samplerate,
                    capture_samplerate,
                    chunksize,
                    processing_params.clone(),
                );

                // Spawn processing thread
                let status_channel_clone = status_channel.clone();
                let capture_status_clone = capture_status.clone();
                let quitter = MainLoopQuitter::new(&mainloop);
                let processing_handle = thread::spawn(move || {
                    let thread_handle = match promote_current_thread_to_real_time(
                        chunksize as u32,
                        samplerate as u32,
                    ) {
                        Ok(h) => {
                            debug!("Capture outer thread has real-time priority.");
                            Some(h)
                        }
                        Err(err) => {
                            warn!(
                                "Capture outer thread could not get real time priority, error: {err}."
                            );
                            None
                        }
                    };
                    let mut averager = countertimer::TimeAverage::new();
                    let mut watcher_averager = countertimer::TimeAverage::new();
                    // Sample rate measured over the last completed `rate_measure_interval`
                    // window, kept separate from the short update cadence.
                    let mut measured_rate = 0.0;
                    let mut silence_counter = countertimer::SilenceCounter::new(
                        silence_threshold,
                        silence_timeout,
                        capture_samplerate,
                        chunksize,
                    );
                    let mut value_range;
                    let mut rate_adjust = 0.0;
                    let mut state = ProcessingState::Running;
                    let mut chunk_stats = ChunkStats {
                        rms: vec![0.0; channels],
                        peak: vec![0.0; channels],
                    };
                    let mut rms_values = Vec::new();
                    let mut peak_values = Vec::new();
                    let used_channels = capture_status_clone.read().used_channels.clone();
                    let mut channel_mask = Vec::with_capacity(channels);
                    let chunksize_bytes = channels * chunksize * store_bytes_per_sample;
                    // Pre-allocated buffer for capture data (sized for max resampler input)
                    let max_capture_bytes = if resampler.is_some() {
                        // Resampler might need more input frames
                        4 * chunksize_bytes
                    } else {
                        chunksize_bytes
                    };
                    let mut data_buffer = vec![0u8; max_capture_bytes];

                    loop {
                        // Check for commands
                        match handle_capture_command(command_channel.try_recv(), &mut rate_adjust, &mut resampler, async_src, false) {
                            CommandOutcome::Continue | CommandOutcome::SetPitch(_) => {}
                            CommandOutcome::Exit => {
                                exit_flag.store(true, Ordering::Relaxed);
                                send_capture_done(&channel, &status_channel_clone);
                                break;
                            }
                            CommandOutcome::Disconnected => break,
                        }

                        // Calculate needed bytes for resampler or direct output
                        let capture_bytes = nbr_capture_bytes(
                            &resampler,
                            chunksize_bytes,
                            channels,
                            store_bytes_per_sample,
                        );

                        let mut tries = 0;
                        // Wait until ring buffer has enough data for a complete chunk
                        // Abort wait after 50 notifications if there still is not enough data.
                        while rb_consumer.occupied_len() < capture_bytes && tries < 50 {
                            // Wait for notification from callback (with timeout)
                            let _ = notify_rx.recv_timeout(std::time::Duration::from_millis(20));
                            tries += 1;
                        }
                        if rb_consumer.occupied_len() < capture_bytes {
                            warn!(
                                "Capture: waited 1s but only got {} of {} bytes, skipping chunk",
                                rb_consumer.occupied_len(),
                                capture_bytes
                            );
                            continue;
                        }

                        // Pop exactly the needed bytes into pre-allocated buffer
                        rb_consumer.pop_slice(&mut data_buffer[0..capture_bytes]);
                        averager.add_value(capture_bytes);
                        watcher_averager.add_value(capture_bytes);
                        if watcher_averager.larger_than_millis(rate_measure_interval_ms) {
                            let bytes_per_sec = watcher_averager.average();
                            watcher_averager.restart();
                            measured_rate =
                                bytes_per_sec / (channels * store_bytes_per_sample) as f64;
                            trace!("Measured sample rate is {measured_rate:.1} Hz");
                        }

                        used_channels.copy_to(&mut channel_mask);

                        // Convert to audio chunk
                        let mut chunk = buffer_to_chunk_rawbytes(
                            &data_buffer[0..capture_bytes],
                            channels,
                            &binary_format,
                            capture_bytes,
                            &channel_mask,
                            false,
                        );

                        chunk.update_stats(&mut chunk_stats);
                        value_range = chunk.maxval - chunk.minval;

                        // Update capture status
                        if let Some(capture_status) = capture_status_clone.try_upgradable_read() {
                            if averager.larger_than_millis(capture_status.update_interval as u64) {
                                averager.restart();
                                if let Ok(mut capture_status) = RwLockUpgradableReadGuard::try_upgrade(capture_status) {
                                    capture_status.measured_samplerate = measured_rate as usize;
                                    capture_status.signal_range = value_range.to_f32();
                                    capture_status.rate_adjust = rate_adjust as f32;
                                    crate::update_capture_state(&mut capture_status, state);
                                }
                                else {
                                    xtrace!("Capture status upgrade blocked, skip update.");
                                }
                            }
                        }
                        else {
                            xtrace!("Capture status blocked, skip update.");
                        }
                        crate::push_capture_audio_buffer(&capture_status_clone, &chunk);
                        crate::update_capture_signal_status(
                            &capture_status_clone,
                            &chunk_stats,
                            &mut rms_values,
                            &mut peak_values,
                        );

                        state = silence_counter.update(value_range);

                        if state == ProcessingState::Running {
                            if let Some(resampl) = &mut resampler {
                                resampl.resample_chunk(&mut chunk, chunksize, channels);
                            }
                            let msg = AudioMessage::Audio(chunk);
                            if channel.send(msg).is_err() {
                                info!("Processing thread has already stopped.");
                                exit_flag.store(true, Ordering::Relaxed);
                                break;
                            }
                        } else if state == ProcessingState::Paused {
                            let msg = AudioMessage::Pause;
                            if channel.send(msg).is_err() {
                                info!("Processing thread has already stopped.");
                                exit_flag.store(true, Ordering::Relaxed);
                                break;
                            }
                        }
                    }

                    if let Some(h) = thread_handle {
                        match demote_current_thread_from_real_time(h) {
                            Ok(_) => debug!("Capture outer thread returned to normal priority."),
                            Err(_) => {
                                warn!(
                                    "Could not bring the outer capture thread back to normal priority."
                                )
                            }
                        };
                    }
                    // Signal mainloop to quit - pw_main_loop_quit is thread-safe
                    quitter.quit();
                });

                // Run PipeWire main loop
                mainloop.run();

                // Wait for processing thread
                let _ = processing_handle.join();
                if let Some(h) = thread_handle {
                    match demote_current_thread_from_real_time(h) {
                        Ok(_) => debug!("Capture inner thread returned to normal priority."),
                        Err(_) => {
                            warn!(
                                "Could not bring the inner capture thread back to normal priority."
                            )
                        }
                    };
                }
            })
            .unwrap();
        Ok(Box::new(handle))
    }
}
