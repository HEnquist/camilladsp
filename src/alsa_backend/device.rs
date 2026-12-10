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
use crate::audiochunk::ChunkStats;
use crate::audiodevice::*;
use crate::config::{AlsaSampleFormat, Resampler};
use crate::utils::conversions::{buffer_to_chunk_rawbytes, chunk_to_buffer_rawbytes};
use crate::utils::countertimer;
use crate::utils::ringbuffer::{BacklogTrimmer, on_playback_restart};
use crate::utils::rt_priority::{
    demote_current_thread_from_real_time, promote_current_thread_to_real_time,
};
use alsa::ctl::{Ctl, ElemId, ElemIface, ElemType, ElemValue};
use alsa::hctl::{Elem, HCtl};
use alsa::pcm::{Access, Format, Frames, HwParams};
use alsa::poll::Descriptors;
use alsa::{Direction, PCM, ValueOr};
use alsa_sys;
use crossbeam_channel;
use nix::errno::Errno;
use parking_lot::{Mutex, RwLock, RwLockUpgradableReadGuard};
use std::ffi::CString;
use std::fmt::Debug;
use std::sync::LazyLock;
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::Instant;

use crate::CommandMessage;
use crate::ProcessingState;
use crate::Res;
use crate::StatusMessage;
use crate::alsa_backend::buffermanager::{
    CaptureBufferManager, DeviceBufferManager, PlaybackBufferManager,
};
use crate::alsa_backend::utils::{
    CaptureElements, CaptureParams, CaptureResult, ElemData, FileDescriptors, PlaybackParams,
    STALLED_AT_END_OF_STREAM, capture_time, drain_playback, ensure_capture_running, find_elem,
    list_channels_as_text, list_device_names, list_formats_as_text, list_samplerates_as_text,
    pick_preferred_format, process_events, recover_suspended_pcm, restart_capture_pcm,
    resume_capture_pcm, state_desc, sync_linked_controls,
};
use crate::utils::rate_controller::{LevelReading, RateAdjustReporter};
use crate::utils::resampling::{ChunkResampler, new_resampler, resampler_is_async};
use crate::{CaptureStatus, PlaybackStatus, ProcessingParameters, SHUTDOWN_REQUESTED};

static ALSA_MUTEX: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

pub struct AlsaPlaybackDevice {
    pub devname: String,
    pub samplerate: usize,
    pub chunksize: usize,
    pub channels: usize,
    pub sample_format: Option<AlsaSampleFormat>,
    pub target_level: usize,
    pub adjust_period: f32,
    pub enable_rate_adjust: bool,
    /// Drop the backlog that arrives after a restart, see `BacklogTrimmer`.
    pub trim_backlog: bool,
}

pub struct AlsaCaptureDevice {
    pub devname: String,
    pub samplerate: usize,
    pub capture_samplerate: usize,
    pub resampler_config: Option<Resampler>,
    pub chunksize: usize,
    pub channels: usize,
    pub sample_format: Option<AlsaSampleFormat>,
    pub silence_threshold: f64,
    pub silence_timeout: f64,
    pub stop_on_rate_change: bool,
    pub rate_measure_interval: f32,
    pub stop_on_inactive: bool,
    pub link_volume_control: Option<String>,
    pub link_mute_control: Option<String>,
    pub enable_rate_adjust: bool,
}

struct CaptureChannels {
    audio: AudioSender,
    status: crossbeam_channel::Sender<StatusMessage>,
    command: crossbeam_channel::Receiver<CommandMessage>,
}

struct PlaybackChannels {
    audio: AudioReceiver,
    status: crossbeam_channel::Sender<StatusMessage>,
}

#[derive(Debug)]
enum PlaybackResult {
    Normal,
    /// Played after starting the device again, from empty up to the target level.
    Restarted,
    Stalled,
}

/// Play a buffer.
fn play_buffer(
    mut buffer: &[u8],
    pcmdevice: &alsa::PCM,
    io: &alsa::pcm::IO<u8>,
    millis_per_frame: f32,
    bytes_per_frame: usize,
    queued_frames: Frames,
    buf_manager: &PlaybackBufferManager,
) -> Res<PlaybackResult> {
    let play_start = Instant::now();
    let mut restarted = false;
    let playback_state = pcmdevice.state_raw();
    xtrace!("Playback state {:?}", playback_state);
    if playback_state < 0 {
        // This should never happen but sometimes does anyway,
        // for example if a USB device is unplugged.
        let nixerr = Errno::from_raw(-playback_state);
        error!(
            "PB: Alsa snd_pcm_state() of playback device returned an unexpected error: {nixerr}"
        );
        return Err(Box::new(nixerr));
    } else if playback_state == alsa_sys::SND_PCM_STATE_XRUN as i32 {
        warn!("PB: Prepare playback after buffer underrun");
        pcmdevice.prepare()?;
        buf_manager.sleep_for_target_delay(millis_per_frame, play_start, queued_frames);
        restarted = true;
    } else if playback_state == alsa_sys::SND_PCM_STATE_SUSPENDED as i32 {
        recover_suspended_pcm(pcmdevice, "PB")?;
        buf_manager.sleep_for_target_delay(millis_per_frame, play_start, queued_frames);
        restarted = true;
    } else if playback_state == alsa_sys::SND_PCM_STATE_PREPARED as i32 {
        info!("PB: Starting playback from Prepared state");
        restarted = true;
        // This sleep applies for the first chunk and in combination with the threshold=1 (i.e. start at first write)
        // and the next chunk generates the initial target delay.
        buf_manager.sleep_for_target_delay(millis_per_frame, play_start, queued_frames);
    } else if playback_state == alsa_sys::SND_PCM_STATE_PAUSED as i32 {
        debug!("PB: Device is in paused state, unpausing.");
        if let Err(err) = pcmdevice.pause(false) {
            warn!("Error unpausing playback device {err:?}");
        }
    } else if playback_state != alsa_sys::SND_PCM_STATE_RUNNING as i32 {
        warn!(
            "PB: device is in an unexpected state: {}",
            state_desc(playback_state as u32)
        );
    }

    let frames_to_write = buffer.len() / bytes_per_frame;
    let mut retry_count: usize = 0;
    loop {
        retry_count += 1;
        if retry_count >= 100 {
            warn!("PB: giving up after {retry_count} write attempts");
            return Err(DeviceError::new("Aborting playback after too many write attempts").into());
        }
        let timeout_millis = (2.0 * millis_per_frame * frames_to_write as f32) as u32;
        trace!("PB: write try {retry_count}, pcmdevice.wait with timeout {timeout_millis} ms");
        let start = if log_enabled!(log::Level::Trace) {
            Some(Instant::now())
        } else {
            None
        };
        match pcmdevice.wait(Some(timeout_millis)) {
            Ok(true) => {
                trace!(
                    "PB: device waited for {:?}, ready",
                    start.map(|s| s.elapsed())
                );
            }
            Ok(false) => {
                trace!("PB: Wait timed out, playback device takes too long to drain buffer");
                return Ok(PlaybackResult::Stalled);
            }
            Err(err) => match Errno::from_raw(err.errno()) {
                Errno::EPIPE => {
                    warn!("PB: wait underrun, trying to recover. Error: {err}");
                    trace!("snd_pcm_prepare");
                    pcmdevice.prepare()?;
                    restarted = true;
                }
                Errno::ESTRPIPE => {
                    warn!("PB: wait interrupted by suspend, trying to recover. Error: {err}");
                    recover_suspended_pcm(pcmdevice, "PB")?;
                    buf_manager.sleep_for_target_delay(millis_per_frame, play_start, queued_frames);
                    restarted = true;
                }
                _ => {
                    warn!(
                        "PB: device failed while waiting for available buffer space, error: {err}"
                    );
                    return Err(Box::new(err));
                }
            },
        }

        //trace!("Delay BEFORE writing {} is {:?} frames",  buffer.len() / bytes_per_frame, pcmdevice.status().ok().map(|status| status.get_delay()));
        match io.writei(buffer) {
            Ok(frames_written) => {
                let cur_frames_to_write = buffer.len() / bytes_per_frame;
                //trace!("Delay AFTER writing {} is {:?} frames", frames_written, pcmdevice.status().ok().map(|status| status.get_delay()));
                if frames_written == cur_frames_to_write {
                    trace!("PB: wrote {frames_written} frames to playback device as requested");
                    break;
                } else {
                    trace!(
                        "PB: wrote {frames_written} instead of requested {cur_frames_to_write}, trying again to write the rest"
                    );
                    buffer = &buffer[frames_written * bytes_per_frame..];
                    // repeat writing
                    continue;
                }
            }
            Err(err) => match Errno::from_raw(err.errno()) {
                Errno::EAGAIN => {
                    trace!("PB: encountered EAGAIN error on write, trying again");
                    continue;
                }
                Errno::EPIPE => {
                    warn!("PB: write underrun, trying to recover. Error: {err}");
                    trace!("snd_pcm_prepare");
                    pcmdevice.prepare()?;
                    buf_manager.sleep_for_target_delay(millis_per_frame, play_start, queued_frames);
                    io.writei(buffer)?;
                    restarted = true;
                    break;
                }
                Errno::ESTRPIPE => {
                    warn!("PB: write interrupted by suspend, trying to recover. Error: {err}");
                    recover_suspended_pcm(pcmdevice, "PB")?;
                    buf_manager.sleep_for_target_delay(millis_per_frame, play_start, queued_frames);
                    restarted = true;
                    continue;
                }
                _ => {
                    warn!("PB: write failed, error: {err}");
                    return Err(Box::new(err));
                }
            },
        };
    }
    if restarted {
        Ok(PlaybackResult::Restarted)
    } else {
        Ok(PlaybackResult::Normal)
    }
}

/// Capture a buffer.
#[allow(clippy::too_many_arguments)]
fn capture_buffer(
    mut buffer: &mut [u8],
    pcmdevice: &alsa::PCM,
    io: &alsa::pcm::IO<u8>,
    frames_to_read: usize,
    fds: &mut FileDescriptors,
    ctl: &Option<Ctl>,
    hctl: &Option<HCtl>,
    elems: &CaptureElements,
    status_channel: &crossbeam_channel::Sender<StatusMessage>,
    params: &mut CaptureParams,
    processing_params: &Arc<ProcessingParameters>,
) -> Res<CaptureResult> {
    if SHUTDOWN_REQUESTED.load(std::sync::atomic::Ordering::Relaxed) {
        return Ok(CaptureResult::Done);
    }
    ensure_capture_running(pcmdevice)?;
    // `frames_to_read` is counted on the capture side, so the wait timeout must be
    // derived from the capture rate and not the pipeline rate.
    let millis_per_chunk = 1000.0 * frames_to_read as f32 / params.capture_samplerate as f32;

    loop {
        let mut timeout_millis = (8.0 * millis_per_chunk) as u32;
        if timeout_millis < 20 {
            timeout_millis = 20;
        }
        let start = if log_enabled!(log::Level::Trace) {
            Some(Instant::now())
        } else {
            None
        };
        trace!("Capture pcmdevice.wait with timeout {timeout_millis} ms");
        let mut remaining_timeout_millis = timeout_millis;
        loop {
            if SHUTDOWN_REQUESTED.load(std::sync::atomic::Ordering::Relaxed) {
                return Ok(CaptureResult::Done);
            }
            let poll_slice_millis = remaining_timeout_millis.min(20);
            match fds.wait(poll_slice_millis as i32) {
                Ok(pollresult) => {
                    if pollresult.poll_res == 0 {
                        if remaining_timeout_millis <= poll_slice_millis {
                            trace!(
                                "Wait timed out, capture device takes too long to capture frames"
                            );
                            return Ok(CaptureResult::Stalled);
                        }
                        remaining_timeout_millis -= poll_slice_millis;
                        continue;
                    }
                    if pollresult.ctl {
                        trace!("Got a control event");
                        if let Some(c) = ctl {
                            let event_result =
                                process_events(c, elems, status_channel, params, processing_params);
                            match event_result {
                                CaptureResult::Done => return Ok(event_result),
                                CaptureResult::Stalled => debug!("Capture device is stalled"),
                                CaptureResult::Normal => {}
                            };
                        }
                        if let Some(h) = hctl {
                            let ev = h.handle_events().unwrap();
                            trace!("hctl handle events {ev}");
                        }
                    }
                    if pollresult.pcm {
                        trace!("Capture waited for {:?}", start.map(|s| s.elapsed()));
                        break;
                    }
                    remaining_timeout_millis =
                        remaining_timeout_millis.saturating_sub(poll_slice_millis);
                }
                Err(err) => match Errno::from_raw(err.errno()) {
                    Errno::EPIPE => {
                        warn!("Capture: wait overrun, trying to recover. Error: {err}");
                        restart_capture_pcm(pcmdevice)?;
                        break;
                    }
                    Errno::ESTRPIPE => {
                        warn!(
                            "Capture: wait interrupted by suspend, trying to recover. Error: {err}"
                        );
                        resume_capture_pcm(pcmdevice)?;
                        break;
                    }
                    _ => {
                        warn!(
                            "Capture: device failed while waiting for available frames, error: {err}"
                        );
                        return Err(Box::new(err));
                    }
                },
            }
        }
        if SHUTDOWN_REQUESTED.load(std::sync::atomic::Ordering::Relaxed) {
            return Ok(CaptureResult::Done);
        }
        match io.readi(buffer) {
            Ok(frames_read) => {
                let frames_req = buffer.len() / params.bytes_per_frame;
                if frames_read == frames_req {
                    trace!("Capture read {frames_read} frames as requested");
                    return Ok(CaptureResult::Normal);
                } else {
                    warn!(
                        "Capture read {frames_read} frames instead of the requested {frames_req}"
                    );
                    buffer = &mut buffer[frames_read * params.bytes_per_frame..];
                    // repeat reading
                    continue;
                }
            }
            Err(err) => match Errno::from_raw(err.errno()) {
                Errno::EIO => {
                    warn!("Capture: read failed with error: {err}");
                    return Err(Box::new(err));
                }
                Errno::EAGAIN => {
                    trace!("Capture: encountered EAGAIN error on read, trying again");
                    continue;
                }
                Errno::EPIPE => {
                    warn!("Capture: read overrun, trying to recover. Error: {err}");
                    restart_capture_pcm(pcmdevice)?;
                    continue;
                }
                Errno::ESTRPIPE => {
                    warn!("Capture: read interrupted by suspend, trying to recover. Error: {err}");
                    resume_capture_pcm(pcmdevice)?;
                    continue;
                }
                _ => {
                    warn!("Capture failed, error: {err}");
                    return Err(Box::new(err));
                }
            },
        };
    }
}

/// Open an Alsa PCM device
fn open_pcm(
    devname: String,
    samplerate: u32,
    channels: u32,
    sample_format: &Option<AlsaSampleFormat>,
    buf_manager: &mut dyn DeviceBufferManager,
    capture: bool,
) -> Res<(alsa::PCM, AlsaSampleFormat)> {
    let direction = if capture { "Capture" } else { "Playback" };
    debug!(
        "Available {} devices: {:?}",
        direction,
        list_device_names(capture)
    );
    // Acquire the lock
    let _lock = ALSA_MUTEX.lock();
    // Open the device
    let pcmdev = if capture {
        alsa::PCM::new(&devname, Direction::Capture, true)?
    } else {
        alsa::PCM::new(&devname, Direction::Playback, true)?
    };
    // Set hardware parameters
    let chosen_format;
    {
        let hwp = HwParams::any(&pcmdev)?;

        // Set number of channels
        debug!("{}: {}", direction, list_channels_as_text(&hwp));
        debug!("{direction}: setting channels to {channels}");
        hwp.set_channels(channels)?;

        // Set samplerate
        debug!("{}: {}", direction, list_samplerates_as_text(&hwp));
        debug!("{direction}: setting rate to {samplerate}");
        hwp.set_rate(samplerate, ValueOr::Nearest)?;

        // Set sample format
        debug!("{}: {}", direction, list_formats_as_text(&hwp));
        chosen_format = match sample_format {
            Some(sfmt) => *sfmt,
            None => {
                let preferred = pick_preferred_format(&hwp)
                    .ok_or(DeviceError::new("Unable to find a supported sample format"))?;
                debug!("{direction}: Picked sample format {preferred:?}");
                preferred
            }
        };
        debug!("{direction}: setting format to {chosen_format:?}");
        match chosen_format {
            AlsaSampleFormat::S16_LE => hwp.set_format(Format::s16())?,
            AlsaSampleFormat::S24_4_LE => hwp.set_format(Format::s24())?,
            AlsaSampleFormat::S24_3_LE => hwp.set_format(Format::s24_3())?,
            AlsaSampleFormat::S32_LE => hwp.set_format(Format::s32())?,
            AlsaSampleFormat::F32_LE => hwp.set_format(Format::float())?,
            AlsaSampleFormat::F64_LE => hwp.set_format(Format::float64())?,
        }

        // Set access mode, buffersize and periods
        hwp.set_access(Access::RWInterleaved)?;
        buf_manager.apply_buffer_size(&hwp)?;
        buf_manager.apply_period_size(&hwp)?;

        // Apply
        pcmdev.hw_params(&hwp)?;
    }
    {
        // Set software parameters
        let hwp = pcmdev.hw_params_current()?;
        let swp = pcmdev.sw_params_current()?;
        buf_manager.apply_start_threshold(&swp)?;
        buf_manager.apply_avail_min(&swp)?;
        debug!("Opening {direction} device \"{devname}\" with parameters: {hwp:?}, {swp:?}");
        pcmdev.sw_params(&swp)?;
        debug!("{direction} device \"{devname}\" successfully opened");
    }
    Ok((pcmdev, chosen_format))
}

fn playback_loop_bytes(
    channels: PlaybackChannels,
    pcmdevice: &alsa::PCM,
    params: PlaybackParams,
    buf_manager: &PlaybackBufferManager,
) {
    let mut chunk_stats = ChunkStats {
        rms: vec![0.0; params.channels],
        peak: vec![0.0; params.channels],
    };
    let mut rms_values = Vec::new();
    let mut peak_values = Vec::new();
    let clipped_counter = params.playback_status.read().clipped_samples.clone();
    let mut conversion_result;
    let millis_per_frame: f32 = 1000.0 / params.samplerate as f32;
    let mut device_stalled = false;
    let mut pcm_paused = false;
    let can_pause = pcmdevice
        .hw_params_current()
        .map(|p| p.can_pause())
        .unwrap_or_default();
    if can_pause {
        debug!("Playback device supports pausing the stream")
    }
    let io = pcmdevice.io_bytes();
    debug!("Playback loop uses a buffer of {} frames", params.chunksize);
    let mut buffer = vec![0u8; params.chunksize * params.bytes_per_frame];
    let zero_stall_buf =
        vec![0u8; buf_manager.data().buffersize() as usize * params.bytes_per_frame];
    let pcminfo = pcmdevice.info().unwrap();
    let card = pcminfo.get_card();
    let device = pcminfo.get_device();
    let subdevice = pcminfo.get_subdevice();
    let mut element_uac2_gadget: Option<Elem> = None;
    // Virtual devices such as pcm plugins don't have a hw card ID
    // Only try to create the HCtl when the device has an ID
    let h = (card >= 0).then(|| HCtl::new(&format!("hw:{card}"), false).unwrap());
    if let Some(h) = &h {
        h.load().unwrap();
        let mut elid_uac2_gadget = ElemId::new(ElemIface::PCM);
        elid_uac2_gadget.set_device(device);
        elid_uac2_gadget.set_subdevice(subdevice);
        elid_uac2_gadget.set_name(&CString::new("Playback Pitch 1000000").unwrap());
        element_uac2_gadget = h.find_elem(&elid_uac2_gadget);
    }
    if element_uac2_gadget.is_some() {
        info!("Playback device supports rate adjust");
    }

    let mut rate_reporter = RateAdjustReporter::new(
        params.samplerate,
        params.adjust_period,
        params.target_level,
        params.adjust_enabled,
        params.processing_params.clone(),
    );
    if let Some(elem) = &element_uac2_gadget {
        // The pitch is written as the reciprocal of the capture speed, and keeps its value
        // between sessions.
        if let Some(value) = elem
            .read()
            .ok()
            .and_then(|v| v.get_integer(0))
            .filter(|v| *v > 0)
        {
            rate_reporter.playback_clock_speed(1_000_000.0 / value as f64);
        }
    }
    let mut backlog_trimmer = BacklogTrimmer::new(
        params.trim_backlog,
        params.target_level,
        params.chunksize,
        params.samplerate,
    );
    trace!("PB: {buf_manager:?}");
    let thread_handle = match promote_current_thread_to_real_time(
        params.chunksize as u32,
        params.samplerate as u32,
    ) {
        Ok(h) => {
            debug!("Playback thread has real-time priority.");
            Some(h)
        }
        Err(err) => {
            warn!("Playback thread could not get real time priority, error: {err}");
            None
        }
    };
    loop {
        let eos_in_drain = if device_stalled {
            drain_check_eos(&channels.audio)
        } else {
            None
        };
        let msg = match eos_in_drain {
            Some(eos) => Ok(eos),
            None => {
                /* waiting for a new message */
                //trace!("PB: delay BEFORE chunk recv: {:?} frames", pcmdevice.status().ok().map(|status| status.get_delay()));
                channels.audio.recv()
            } /* waiting for a new message */
        };
        match msg {
            Ok(AudioMessage::Audio(chunk)) => {
                // measure delay only on running non-stalled device
                let avail_at_chunk_recvd = if !device_stalled
                    && pcmdevice.state_raw() == alsa_sys::SND_PCM_STATE_RUNNING as i32
                {
                    pcmdevice.avail().ok()
                } else {
                    None
                };
                let latency = chunk.capture_to_send();
                let waiting_chunks_in_channel = channels.audio.len();
                trace!(
                    "Avail frames in buffer: {avail_at_chunk_recvd:?}, waiting chunks in channel: {waiting_chunks_in_channel}"
                );
                //trace!("PB: Avail at chunk rcvd: {:?}", avail_at_chunk_recvd);
                let level = avail_at_chunk_recvd.map(|avail| {
                    buf_manager.current_delay(avail).max(0) as usize
                        + params.chunksize * waiting_chunks_in_channel
                });
                if backlog_trimmer.drop_chunk(level) {
                    // The levels measured with the backlog in place would push rate adjust
                    // the wrong way.
                    rate_reporter.interrupt();
                    continue;
                }
                chunk.update_stats(&mut chunk_stats);
                crate::push_playback_audio_buffer(&params.playback_status, &chunk);
                conversion_result =
                    chunk_to_buffer_rawbytes(chunk, &mut buffer, &params.sample_format);

                let playback_res = play_buffer(
                    &buffer,
                    pcmdevice,
                    &io,
                    millis_per_frame,
                    params.bytes_per_frame,
                    (params.chunksize * waiting_chunks_in_channel) as Frames,
                    buf_manager,
                );
                pcm_paused = false;
                if let Ok(PlaybackResult::Restarted) = playback_res {
                    on_playback_restart(&mut backlog_trimmer, &mut rate_reporter);
                }
                device_stalled = match playback_res {
                    Ok(PlaybackResult::Normal | PlaybackResult::Restarted) => {
                        if device_stalled {
                            info!("PB: device resumed normal operation");
                            // The buffer accumulated outdated samples while the device was
                            // stalled. Drop them so playback restarts from Prepared at the target
                            // level, instead of carrying extra stale samples to the rate controller.
                            pcmdevice
                                .drop()
                                .unwrap_or_else(|err| warn!("PB: Playback error {err:?}"));
                            pcmdevice
                                .prepare()
                                .unwrap_or_else(|err| warn!("PB: Playback error {err:?}"));
                            rate_reporter.interrupt();
                        }
                        false
                    }
                    Ok(PlaybackResult::Stalled) => {
                        if !device_stalled {
                            // first stall detected
                            info!("PB: device stalled");
                            // restarting the device to drop outdated samples
                            pcmdevice
                                .drop()
                                .unwrap_or_else(|err| warn!("PB: Playback error {err:?}"));
                            pcmdevice
                                .prepare()
                                .unwrap_or_else(|err| warn!("PB: Playback error {err:?}"));
                            // Write preallocated zeros so pcmdevice.wait can detect when playback starts draining again.
                            let stall_bytes =
                                buf_manager.frames_to_stall() as usize * params.bytes_per_frame;
                            match io.writei(&zero_stall_buf[..stall_bytes]) {
                                Ok(frames) => {
                                    trace!("PB: Wrote {frames} zero frames");
                                }
                                Err(err) => {
                                    warn!("PB: Writing stall-check zeros failed with {err:?}");
                                }
                            };
                        }
                        true
                    }
                    Err(msg) => {
                        channels
                            .status
                            .send(StatusMessage::PlaybackError(msg.to_string()))
                            .unwrap_or(());
                        device_stalled
                    }
                };
                if !device_stalled {
                    // updates only for non-stalled device
                    crate::update_playback_signal_status(
                        &params.playback_status,
                        &chunk_stats,
                        &mut rms_values,
                        &mut peak_values,
                        conversion_result.1,
                        &clipped_counter,
                    );
                    let speed = avail_at_chunk_recvd.and_then(|avail| {
                        let delay = buf_manager.current_delay(avail);
                        rate_reporter.update(
                            LevelReading {
                                device: delay as f64,
                                queued: (params.chunksize * waiting_chunks_in_channel) as f64,
                                latency,
                            },
                            &params.playback_status,
                        )
                    });
                    if let Some(speed) = speed {
                        if let Some(elem_uac2_gadget) = &element_uac2_gadget {
                            // speed is reciprocal on playback side
                            let clock = speed.clock;
                            let res = ElemValue::new(ElemType::Integer).and_then(|mut elval| {
                                elval.set_integer(0, (1_000_000.0 / clock) as i32);
                                elem_uac2_gadget.write(&elval)
                            });
                            match res {
                                Ok(_) => {
                                    debug!("Set gadget playback speed to {clock}")
                                }
                                Err(err) => {
                                    warn!("Failed to set the gadget playback pitch: {err}")
                                }
                            }
                        } else {
                            debug!("Send SetSpeed message for speed {speed:?}");
                            channels
                                .status
                                .send(StatusMessage::SetSpeed(speed))
                                .unwrap_or(());
                        }
                    }
                }
            }
            Ok(AudioMessage::Pause) => {
                trace!("PB: Pause message received");
                rate_reporter.interrupt();
                if can_pause && !pcm_paused {
                    debug!("Pausing playback device");
                    let pause_res = pcmdevice.pause(true);
                    trace!("pcm_pause result {pause_res:?}");
                    if pause_res.is_ok() {
                        pcm_paused = true
                    }
                }
            }
            Ok(AudioMessage::EndOfStream) => {
                let status = if device_stalled {
                    // A stalled device would never play what is left, so draining it
                    // could only time out.
                    StatusMessage::PlaybackError(STALLED_AT_END_OF_STREAM.to_string())
                } else if !pcm_paused
                    && let Err(err) = drain_playback(
                        pcmdevice,
                        params.samplerate,
                        &params.processing_params.playback_drain_cancelled,
                    )
                {
                    StatusMessage::PlaybackError(err.to_string())
                } else {
                    StatusMessage::PlaybackDone
                };
                channels.status.send(status).unwrap_or(());
                break;
            }
            Err(err) => {
                error!("PB: Message channel error: {err}");
                channels
                    .status
                    .send(StatusMessage::PlaybackError(err.to_string()))
                    .unwrap_or(());
                // Only make a best-effort drain after the channel failed.
                if !pcm_paused {
                    let drain_res = pcmdevice.drain();
                    trace!("pcm_drain result {drain_res:?}");
                }
                break;
            }
        }
    }
    if let Some(h) = thread_handle {
        match demote_current_thread_from_real_time(h) {
            Ok(_) => {
                debug!("Playback thread returned to normal priority.")
            }
            Err(_) => {
                warn!("Could not bring the playback thread back to normal priority.")
            }
        };
    }
}

fn drain_check_eos(audio: &AudioReceiver) -> Option<AudioMessage> {
    let mut eos: Option<AudioMessage> = None;
    while let Ok(msg) = audio.try_recv() {
        if let AudioMessage::EndOfStream = msg {
            eos = Some(msg);
        }
    }
    eos
}

fn capture_loop_bytes(
    channels: CaptureChannels,
    pcmdevice: &alsa::PCM,
    mut params: CaptureParams,
    mut resampler: Option<ChunkResampler>,
    buf_manager: &mut CaptureBufferManager,
    processing_params: &Arc<ProcessingParameters>,
) {
    let io = pcmdevice.io_bytes();
    let pcminfo = pcmdevice.info().unwrap();
    let card = pcminfo.get_card();
    let device = pcminfo.get_device();
    let subdevice = pcminfo.get_subdevice();

    let fds = pcmdevice.get().unwrap();
    trace!("File descriptors: {fds:?}");
    let nbr_pcm_fds = fds.len();
    let mut file_descriptors = FileDescriptors { fds, nbr_pcm_fds };

    let mut element_loopback: Option<ElemData> = None;
    let mut element_uac2_gadget: Option<ElemData> = None;

    let mut capture_elements = CaptureElements::default();

    // Virtual devices such as pcm plugins don't have a hw card ID
    // Only try to create the HCtl when the device has an ID
    let hctl = (card >= 0).then(|| HCtl::new(&format!("hw:{card}"), true).unwrap());
    let ctl = (card >= 0).then(|| Ctl::new(&format!("hw:{card}"), true).unwrap());

    if let Some(c) = &ctl {
        c.subscribe_events(true).unwrap();
    }

    if let Some(h) = &hctl {
        let ctl_fds = h.get().unwrap();
        file_descriptors.fds.extend(ctl_fds.iter());
        //println!("{:?}", file_descriptors.fds);
        h.load().unwrap();
        element_loopback = find_elem(
            h,
            ElemIface::PCM,
            Some(device),
            Some(subdevice),
            "PCM Rate Shift 100000",
        );
        element_uac2_gadget = find_elem(
            h,
            ElemIface::PCM,
            Some(device),
            Some(subdevice),
            "Capture Pitch 1000000",
        );
        // The controls keep their values between sessions, and the rate controller has to
        // start from the speed the clock already runs at. Both are read the inverse of
        // how SetSpeed writes them.
        let clock_speed = if let Some(elem) = &element_loopback {
            elem.read_as_int()
                .filter(|v| *v > 0)
                .map(|v| 100_000.0 / v as f64)
        } else if let Some(elem) = &element_uac2_gadget {
            elem.read_as_int().map(|v| v as f64 / 1_000_000.0)
        } else {
            None
        };
        if let Some(speed) = clock_speed {
            debug!("Capture clock speed is {speed} at start.");
            processing_params.set_capture_clock_speed(speed);
        }

        capture_elements.find_elements(
            h,
            device,
            subdevice,
            &params.link_volume_control,
            &params.link_mute_control,
        );
        if let Some(c) = &ctl {
            if let Some(ref vol_elem) = capture_elements.volume {
                let vol_db = vol_elem.read_volume_in_db(c);
                info!("Using initial volume from Alsa: {vol_db:?}");
                if let Some(vol) = vol_db {
                    params.linked_volume_value = Some(vol);
                    channels
                        .status
                        .send(StatusMessage::SetVolume(vol))
                        .unwrap_or_default();
                }
            }
            if let Some(ref mute_elem) = capture_elements.mute {
                let active = mute_elem.read_as_bool();
                info!("Using initial active switch from Alsa: {active:?}");
                if let Some(active_val) = active {
                    params.linked_mute_value = Some(!active_val);
                    channels
                        .status
                        .send(StatusMessage::SetMute(!active_val))
                        .unwrap_or_default();
                }
            }
        }
    }
    if element_loopback.is_some() || element_uac2_gadget.is_some() {
        info!("Capture device supports rate adjust");
        if params.samplerate == params.capture_samplerate && resampler.is_some() {
            warn!(
                "Needless 1:1 sample rate conversion active. Not needed since capture device supports rate adjust"
            );
        } else if params.async_src && resampler.is_some() {
            warn!(
                "Async resampler is used but not needed since capture device supports rate adjust. Consider switching to Synchronous type to save CPU time."
            );
        }
    }

    let buffer_frames = buf_manager.data().buffersize() as usize;
    debug!("Capture loop uses a buffer of {buffer_frames} frames");
    let mut buffer = vec![0u8; buffer_frames * params.bytes_per_frame];

    let mut capture_bytes = params.chunksize * params.channels * params.store_bytes_per_sample;
    let mut capture_frames = params.chunksize as Frames;
    let mut averager = countertimer::TimeAverage::new();
    let mut watcher_averager = countertimer::TimeAverage::new();
    let mut valuewatcher = countertimer::ValueWatcher::new(
        params.capture_samplerate as f32,
        RATE_CHANGE_THRESHOLD_VALUE,
        RATE_CHANGE_THRESHOLD_COUNT,
    );
    let rate_measure_interval_ms = (1000.0 * params.rate_measure_interval) as u64;
    let mut rate_adjust = 0.0;
    // Sample rate measured over the last completed `rate_measure_interval` window.
    // Published to the capture status, kept separate from the short update cadence.
    let mut measured_rate = 0.0;
    let mut silence_counter = countertimer::SilenceCounter::new(
        params.silence_threshold,
        params.silence_timeout,
        params.capture_samplerate,
        params.chunksize,
    );
    let mut state = ProcessingState::Running;
    let mut value_range = 0.0;
    let mut device_stalled = false;
    let mut chunk_stats = ChunkStats {
        rms: vec![0.0; params.channels],
        peak: vec![0.0; params.channels],
    };
    let mut rms_values = Vec::new();
    let mut peak_values = Vec::new();
    let used_channels = params.capture_status.read().used_channels.clone();
    let mut channel_mask = Vec::with_capacity(params.channels);
    let thread_handle = match promote_current_thread_to_real_time(
        params.chunksize as u32,
        params.samplerate as u32,
    ) {
        Ok(h) => {
            debug!("Capture thread has real-time priority.");
            Some(h)
        }
        Err(err) => {
            warn!("Capture thread could not get real time priority, error: {err}");
            None
        }
    };
    loop {
        match channels.command.try_recv() {
            Ok(CommandMessage::Exit) => {
                debug!("Exit message received, sending EndOfStream");
                let msg = AudioMessage::EndOfStream;
                channels.audio.send(msg).unwrap_or(());
                channels
                    .status
                    .send(StatusMessage::CaptureDone)
                    .unwrap_or(());
                break;
            }
            Ok(CommandMessage::SetSpeed { speed }) => {
                if let Some(elem_loopback) = &element_loopback {
                    let speed = speed.clock;
                    rate_adjust = speed;
                    debug!("Setting capture loopback speed to {speed}");
                    elem_loopback.write_as_int((100_000.0 / speed) as i32);
                } else if let Some(elem_uac2_gadget) = &element_uac2_gadget {
                    let speed = speed.clock;
                    rate_adjust = speed;
                    debug!("Setting capture gadget speed to {speed}");
                    elem_uac2_gadget.write_as_int((speed * 1_000_000.0) as i32);
                } else if let Some(resampl) = &mut resampler {
                    let speed = speed.resampler;
                    rate_adjust = speed;
                    if params.async_src {
                        debug!("Setting async resampler speed to {speed}");
                        if resampl.set_resample_ratio_relative(speed, true).is_err() {
                            debug!("Failed to set resampling speed to {speed}");
                        }
                    } else {
                        warn!("Requested rate adjust of synchronous resampler. Ignoring request.");
                    }
                } else {
                    rate_adjust = speed.resampler;
                }
            }
            Err(crossbeam_channel::TryRecvError::Empty) => {}
            Err(crossbeam_channel::TryRecvError::Disconnected) => {
                error!("Command channel was closed");
                break;
            }
        };
        let (new_capture_bytes, new_capture_frames) = nbr_capture_bytes_and_frames(
            capture_bytes,
            capture_frames,
            &resampler,
            &params,
            &mut buffer,
        );
        if new_capture_bytes != capture_bytes {
            trace!(
                "Updating capture bytes from {capture_bytes} to {new_capture_bytes}, and frames from {capture_frames} to {new_capture_frames}"
            );
            capture_bytes = new_capture_bytes;
            capture_frames = new_capture_frames;
            // updating sw avail_min for snd_pcm_delay threshold
            update_avail_min(pcmdevice, new_capture_frames, buf_manager).unwrap_or(());
        }
        trace!("Capture: {buf_manager:?}");
        let capture_res = capture_buffer(
            &mut buffer[0..capture_bytes],
            pcmdevice,
            &io,
            capture_frames as usize,
            &mut file_descriptors,
            &ctl,
            &hctl,
            &capture_elements,
            &channels.status,
            &mut params,
            processing_params,
        );
        let captured_at = params
            .rate_adjust
            .then(|| capture_time(pcmdevice, params.capture_samplerate));
        match capture_res {
            Ok(CaptureResult::Normal) => {
                xtrace!("Captured {} bytes", capture_bytes);
                averager.add_value(capture_bytes);
                if let Some(capture_status) = params.capture_status.try_upgradable_read() {
                    if averager.larger_than_millis(capture_status.update_interval as u64) {
                        device_stalled = false;
                        averager.restart();
                        if let Ok(mut capture_status) =
                            RwLockUpgradableReadGuard::try_upgrade(capture_status)
                        {
                            capture_status.measured_samplerate = measured_rate as usize;
                            capture_status.signal_range = value_range.to_f32();
                            capture_status.rate_adjust = rate_adjust as f32;
                            crate::update_capture_state(&mut capture_status, state);
                        } else {
                            xtrace!("capture status upgrade blocked, skip update");
                        }
                    }
                } else {
                    xtrace!("capture status blocked, skip update");
                }
                watcher_averager.add_value(capture_bytes);
                if watcher_averager.larger_than_millis(rate_measure_interval_ms) {
                    let bytes_per_sec = watcher_averager.average();
                    watcher_averager.restart();
                    let measured_rate_f =
                        bytes_per_sec / (params.channels * params.store_bytes_per_sample) as f64;
                    measured_rate = measured_rate_f;
                    let changed = valuewatcher.check_value(measured_rate_f as f32);
                    if changed {
                        warn!("sample rate change detected, last rate was {measured_rate_f} Hz");
                        if params.stop_on_rate_change {
                            let msg = AudioMessage::EndOfStream;
                            channels.audio.send(msg).unwrap_or(());
                            channels
                                .status
                                .send(StatusMessage::CaptureFormatChange(measured_rate_f as usize))
                                .unwrap_or(());
                            break;
                        }
                    }
                    trace!("Measured sample rate is {measured_rate_f:.1} Hz");
                }
            }
            Ok(CaptureResult::Stalled) => {
                // only the first time
                if !device_stalled {
                    info!("Capture device is stalled, processing is stalled");
                    device_stalled = true;
                    // restarting the device to drop outdated samples
                    pcmdevice
                        .drop()
                        .unwrap_or_else(|err| warn!("Capture error {err:?}"));
                    pcmdevice
                        .prepare()
                        .unwrap_or_else(|err| warn!("Capture error {err:?}"));
                    crate::set_capture_state(&params.capture_status, ProcessingState::Stalled);
                }
            }
            Ok(CaptureResult::Done) => {
                info!("Capture stopped");
                let msg = AudioMessage::EndOfStream;
                channels.audio.send(msg).unwrap_or(());
                return;
            }
            Err(msg) => {
                channels
                    .status
                    .send(StatusMessage::CaptureError(msg.to_string()))
                    .unwrap_or(());
                let msg = AudioMessage::EndOfStream;
                channels.audio.send(msg).unwrap_or(());
                return;
            }
        };
        used_channels.copy_to(&mut channel_mask);
        let mut chunk = buffer_to_chunk_rawbytes(
            &buffer[0..capture_bytes],
            params.channels,
            &params.sample_format,
            capture_bytes,
            &channel_mask,
            false,
        );
        if let Some(captured_at) = captured_at {
            chunk.timestamp = captured_at;
        }
        chunk.update_stats(&mut chunk_stats);
        crate::push_capture_audio_buffer(&params.capture_status, &chunk);
        crate::update_capture_signal_status(
            &params.capture_status,
            &chunk_stats,
            &mut rms_values,
            &mut peak_values,
        );
        value_range = chunk.maxval - chunk.minval;
        trace!("Captured chunk with value range {value_range}");
        if device_stalled {
            state = ProcessingState::Stalled;
        } else {
            state = silence_counter.update(value_range);
        }
        if state == ProcessingState::Running {
            if let Some(resampl) = &mut resampler {
                resampl.resample_chunk(&mut chunk, params.chunksize, params.channels);
            }
            let msg = AudioMessage::Audio(chunk);
            if channels.audio.send(msg).is_err() {
                info!("Processing thread has already stopped.");
                break;
            }
        } else if state == ProcessingState::Paused || state == ProcessingState::Stalled {
            let msg = AudioMessage::Pause;
            if channels.audio.send(msg).is_err() {
                info!("Processing thread has already stopped.");
                break;
            }
        }
        sync_linked_controls(processing_params, &mut params, &mut capture_elements, &ctl);
    }
    if let Some(h) = thread_handle {
        match demote_current_thread_from_real_time(h) {
            Ok(_) => {
                debug!("Capture thread returned to normal priority.")
            }
            Err(_) => {
                warn!("Could not bring the capture thread back to normal priority.")
            }
        };
    }
}

fn update_avail_min(
    pcmdevice: &PCM,
    frames: Frames,
    buf_manager: &mut dyn DeviceBufferManager,
) -> Res<()> {
    let swp = pcmdevice.sw_params_current()?;
    buf_manager.update_io_size(&swp, frames)?;
    pcmdevice.sw_params(&swp)?;
    Ok(())
}

fn nbr_capture_bytes_and_frames(
    capture_bytes: usize,
    capture_frames: Frames,
    resampler: &Option<ChunkResampler>,
    params: &CaptureParams,
    buf: &mut Vec<u8>,
) -> (usize, Frames) {
    let (capture_bytes_new, capture_frames_new) = if let Some(resampl) = &resampler {
        xtrace!(
            "Resampler needs {} frames",
            resampl.resampler.input_frames_next()
        );
        let frames = resampl.resampler.input_frames_next();
        (
            frames * params.channels * params.store_bytes_per_sample,
            frames as Frames,
        )
    } else {
        (capture_bytes, capture_frames)
    };
    if capture_bytes_new > buf.len() {
        debug!("Capture buffer too small, extending");
        buf.append(&mut vec![0u8; capture_bytes_new - buf.len()]);
    }
    (capture_bytes_new, capture_frames_new)
}

/// Start a playback thread listening for AudioMessages via a channel.
impl PlaybackDevice for AlsaPlaybackDevice {
    fn start(
        &mut self,
        channel: AudioReceiver,
        barrier: Arc<Barrier>,
        status_channel: crossbeam_channel::Sender<StatusMessage>,
        playback_status: Arc<RwLock<PlaybackStatus>>,
        processing_params: Arc<ProcessingParameters>,
    ) -> Res<Box<thread::JoinHandle<()>>> {
        let devname = self.devname.clone();
        let target_level = if self.target_level > 0 {
            self.target_level
        } else {
            self.chunksize
        };
        let adjust_period = self.adjust_period;
        let adjust_enabled = self.enable_rate_adjust;
        let trim_backlog = self.trim_backlog;
        let samplerate = self.samplerate;
        let chunksize = self.chunksize;
        let channels = self.channels;
        let conf_sample_format = self.sample_format;
        let mut buf_manager =
            PlaybackBufferManager::new(chunksize as Frames, target_level as Frames);
        let handle = thread::Builder::new()
            .name("AlsaPlayback".to_string())
            .spawn(move || {
                match open_pcm(
                    devname,
                    samplerate as u32,
                    channels as u32,
                    &conf_sample_format,
                    &mut buf_manager,
                    false,
                ) {
                    Ok((pcmdevice, sample_format)) => {
                        match status_channel.send(StatusMessage::PlaybackReady) {
                            Ok(()) => {}
                            Err(_err) => {}
                        }
                        let binary_format = sample_format.to_binary_format();
                        let bytes_per_sample = binary_format.bytes_per_sample();
                        barrier.wait();
                        debug!("Starting playback loop");
                        let pb_params = PlaybackParams {
                            channels,
                            target_level,
                            adjust_period,
                            adjust_enabled,
                            trim_backlog,
                            sample_format: binary_format,
                            playback_status,
                            processing_params,
                            bytes_per_frame: channels * bytes_per_sample,
                            samplerate,
                            chunksize,
                        };
                        let pb_channels = PlaybackChannels {
                            audio: channel,
                            status: status_channel,
                        };
                        playback_loop_bytes(pb_channels, &pcmdevice, pb_params, &buf_manager);
                    }
                    Err(err) => {
                        let send_result =
                            status_channel.send(StatusMessage::PlaybackError(err.to_string()));
                        if send_result.is_err() {
                            error!("Playback error: {err}");
                        }
                        barrier.wait();
                    }
                }
            })
            .unwrap();
        Ok(Box::new(handle))
    }
}

/// Start a capture thread providing AudioMessages via a channel
impl CaptureDevice for AlsaCaptureDevice {
    fn start(
        &mut self,
        channel: AudioSender,
        barrier: Arc<Barrier>,
        status_channel: crossbeam_channel::Sender<StatusMessage>,
        command_channel: crossbeam_channel::Receiver<CommandMessage>,
        capture_status: Arc<RwLock<CaptureStatus>>,
        processing_params: Arc<ProcessingParameters>,
    ) -> Res<Box<thread::JoinHandle<()>>> {
        let devname = self.devname.clone();
        let samplerate = self.samplerate;
        let capture_samplerate = self.capture_samplerate;
        let chunksize = self.chunksize;

        let channels = self.channels;
        let silence_timeout = self.silence_timeout;
        let silence_threshold = self.silence_threshold;
        let conf_sample_format = self.sample_format;
        let resampler_config = self.resampler_config;
        let async_src = resampler_is_async(&resampler_config);
        let rate_adjust = self.enable_rate_adjust;
        let stop_on_rate_change = self.stop_on_rate_change;
        let rate_measure_interval = self.rate_measure_interval;
        let stop_on_inactive = self.stop_on_inactive;
        let link_volume_control = self.link_volume_control.clone();
        let link_mute_control = self.link_mute_control.clone();
        let mut buf_manager = CaptureBufferManager::new(
            chunksize as Frames,
            samplerate as f32 / capture_samplerate as f32,
        );

        let handle = thread::Builder::new()
            .name("AlsaCapture".to_string())
            .spawn(move || {
                let resampler = new_resampler(
                    &resampler_config,
                    channels,
                    samplerate,
                    capture_samplerate,
                    chunksize,
                    processing_params.clone(),
                );
                match open_pcm(
                    devname,
                    capture_samplerate as u32,
                    channels as u32,
                    &conf_sample_format,
                    &mut buf_manager,
                    true,
                ) {
                    Ok((pcmdevice, sample_format)) => {
                        match status_channel.send(StatusMessage::CaptureReady) {
                            Ok(()) => {}
                            Err(_err) => {}
                        }
                        let binary_format = sample_format.to_binary_format();
                        let store_bytes_per_sample = binary_format.bytes_per_sample();
                        barrier.wait();
                        debug!("Starting captureloop");
                        let cap_params = CaptureParams {
                            channels,
                            sample_format: binary_format,
                            silence_timeout,
                            silence_threshold,
                            chunksize,
                            store_bytes_per_sample,
                            bytes_per_frame: channels * store_bytes_per_sample,
                            samplerate,
                            capture_samplerate,
                            async_src,
                            rate_adjust,
                            capture_status,
                            stop_on_rate_change,
                            rate_measure_interval,
                            stop_on_inactive,
                            link_volume_control,
                            link_mute_control,
                            linked_mute_value: None,
                            linked_volume_value: None,
                        };
                        let cap_channels = CaptureChannels {
                            audio: channel,
                            status: status_channel,
                            command: command_channel,
                        };
                        capture_loop_bytes(
                            cap_channels,
                            &pcmdevice,
                            cap_params,
                            resampler,
                            &mut buf_manager,
                            &processing_params,
                        );
                    }
                    Err(err) => {
                        let send_result =
                            status_channel.send(StatusMessage::CaptureError(err.to_string()));
                        if send_result.is_err() {
                            error!("Capture error: {err}");
                        }
                        barrier.wait();
                    }
                }
            })
            .unwrap();
        Ok(Box::new(handle))
    }
}
