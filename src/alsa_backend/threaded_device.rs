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
use crate::config::{AlsaSampleFormat, BinarySampleFormat, Resampler};
use crate::utils::capture_command::{CommandOutcome, handle_capture_command};
use crate::utils::conversions::{buffer_to_chunk_rawbytes, chunk_to_buffer_rawbytes};
use crate::utils::countertimer;
use crate::utils::ringbuffer::{BacklogTrimmer, RingBufferFeeder, on_playback_restart};
use crate::utils::rt_channel;
use crate::utils::rt_priority::{
    demote_current_thread_from_real_time, promote_current_thread_to_real_time,
};
use alsa::ctl::{Ctl, ElemIface, ElemType, ElemValue};
use alsa::hctl::{Elem, HCtl};
use alsa::pcm::{Access, Format, Frames, HwParams};
use alsa::poll::Descriptors;
use alsa::{Direction, ValueOr};
use alsa_sys;
use crossbeam_channel;
use nix::errno::Errno;
use parking_lot::{Mutex, RwLock, RwLockUpgradableReadGuard};
use ringbuf::{HeapRb, traits::*};
use std::fmt::Debug;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration, Instant};

use crate::CommandMessage;
use crate::ProcessingState;
use crate::Res;
use crate::StatusMessage;
use crate::alsa_backend::threaded_buffermanager::{
    CaptureBufferManager, DeviceBufferManager, PlaybackBufferManager,
};
use crate::alsa_backend::utils::{
    CaptureElements, CaptureParams, CaptureResult, ElemData, FileDescriptors,
    STALLED_AT_END_OF_STREAM, capture_time, drain_playback, ensure_capture_running, find_elem,
    find_playback_pitch, list_channels_as_text, list_device_names, list_formats_as_text,
    list_samplerates_as_text, open_card_ctl, open_card_hctl, pick_preferred_format, process_events,
    recover_suspended_pcm, restart_capture_pcm, resume_capture_pcm, state_desc,
    sync_linked_controls,
};
use crate::utils::rate_controller::RateAdjustReporter;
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

#[derive(Debug)]
enum PlaybackResult {
    Normal(usize),
    Stalled,
}

fn recover_playback_error(
    pcmdevice: &alsa::PCM,
    err: alsa::Error,
    epipe_msg: &str,
    estrpipe_msg: &str,
    generic_msg: &str,
    prime_after_recover: bool,
) -> Res<bool> {
    match Errno::from_raw(err.errno()) {
        Errno::EPIPE => {
            warn!("{epipe_msg}. Error: {err}");
            trace!("snd_pcm_prepare");
            pcmdevice.prepare()?;
            Ok(prime_after_recover)
        }
        Errno::ESTRPIPE => {
            warn!("{estrpipe_msg}. Error: {err}");
            recover_suspended_pcm(pcmdevice, "PB")?;
            Ok(prime_after_recover)
        }
        _ => {
            warn!("{generic_msg}, error: {err}");
            Err(Box::new(err))
        }
    }
}

/// The number of frames in the device buffer, or `None` when the device is not running.
fn running_device_delay(
    pcmdevice: &alsa::PCM,
    buf_manager: &PlaybackBufferManager,
) -> Option<usize> {
    if pcmdevice.state_raw() != alsa_sys::SND_PCM_STATE_RUNNING as i32 {
        return None;
    }
    pcmdevice
        .avail()
        .ok()
        .map(|avail| buf_manager.current_delay(avail).max(0) as usize)
}

#[allow(clippy::too_many_arguments)]
fn prime_playback_delay(
    pcmdevice: &alsa::PCM,
    io: &alsa::pcm::IO<u8>,
    millis_per_frame: f32,
    bytes_per_frame: usize,
    queued_frames: usize,
    buf_manager: &PlaybackBufferManager,
    silence_buf: &[u8],
    playback_restarted: &AtomicBool,
) -> Res<()> {
    // Data held up before the device may arrive on top of the silence written here,
    // let the outer thread drop it.
    playback_restarted.store(true, Ordering::Release);
    if buf_manager.target_level() == 0 {
        return Ok(());
    }
    // The level is measured when a chunk arrives, just before it is written, when the
    // device holds a chunk less than right after a write. `queued_frames` includes the
    // chunk about to be written, so prime one chunk above the target, to measure the
    // target at the next arrival.
    let target_frames = (buf_manager.target_level() + buf_manager.data.chunksize())
        .min(buf_manager.data.buffersize()) as usize;

    let current_delay = pcmdevice
        .avail()
        .ok()
        .map(|avail| buf_manager.current_delay(avail).max(0) as usize)
        .unwrap_or_default();
    let queued_total = current_delay.saturating_add(queued_frames);
    let missing_frames = target_frames.saturating_sub(queued_total);
    if missing_frames == 0 {
        return Ok(());
    }

    let silence_bytes = missing_frames * bytes_per_frame;
    if silence_bytes > silence_buf.len() {
        return Err(DeviceError::new("Playback silence buffer is too small").into());
    }

    let mut bytes_written = 0usize;
    let mut retries = 0usize;
    let mut timeout_millis = (2.0 * millis_per_frame * buf_manager.data.buffersize() as f32) as u32;
    if timeout_millis < 20 {
        timeout_millis = 20;
    }

    while bytes_written < silence_bytes {
        retries += 1;
        if retries >= 100 {
            return Err(DeviceError::new(
                "Aborting playback silence priming after too many retries",
            )
            .into());
        }

        let slice = &silence_buf[bytes_written..silence_bytes];
        match io.writei(slice) {
            Ok(0) => {
                if !pcmdevice.wait(Some(timeout_millis))? {
                    return Err(DeviceError::new("Timed out while priming playback delay").into());
                }
            }
            Ok(frames_written) => {
                bytes_written += frames_written * bytes_per_frame;
            }
            Err(err) => match Errno::from_raw(err.errno()) {
                Errno::EAGAIN => {
                    if !pcmdevice.wait(Some(timeout_millis))? {
                        return Err(DeviceError::new(
                            "Timed out while waiting to prime playback delay",
                        )
                        .into());
                    }
                }
                _ => {
                    if recover_playback_error(
                        pcmdevice,
                        err,
                        "PB: silence priming underrun, trying to recover",
                        "PB: silence priming interrupted by suspend, trying to recover",
                        "PB: failed to prime playback delay",
                        true,
                    )? {
                        bytes_written = 0;
                    }
                }
            },
        }
    }

    trace!("PB: primed playback delay with {missing_frames} silent frames");
    Ok(())
}

fn prepare_playback_bytes(
    buffer: &mut Vec<u8>,
    write_remainder: &[u8],
    available_bytes: usize,
    bytes_per_frame: usize,
    mut pop_from_ring: impl FnMut(&mut [u8]),
) -> Option<usize> {
    if write_remainder.is_empty() {
        let aligned_bytes = available_bytes - (available_bytes % bytes_per_frame);
        if aligned_bytes == 0 {
            return None;
        }
        if aligned_bytes > buffer.len() {
            buffer.resize(aligned_bytes, 0);
        }
        pop_from_ring(&mut buffer[0..aligned_bytes]);
        Some(aligned_bytes)
    } else {
        let rem = write_remainder.len();
        if rem > buffer.len() {
            buffer.resize(rem, 0);
        }
        buffer[0..rem].copy_from_slice(write_remainder);
        Some(rem)
    }
}

#[allow(clippy::type_complexity, clippy::too_many_arguments)]
fn apply_playback_write_result(
    playback_res: Res<PlaybackResult>,
    bytes_to_play: usize,
    buffer: &[u8],
    queued_bytes: &mut usize,
    write_remainder: &mut Vec<u8>,
    was_stalled: bool,
    status_channel: &crossbeam_channel::Sender<StatusMessage>,
    recover_on_first_stall: Option<(
        &alsa::PCM,
        &alsa::pcm::IO<u8>,
        &PlaybackBufferManager,
        usize,
        &[u8], // pre-allocated zero buffer for stall recovery
    )>,
) -> bool {
    match playback_res {
        Ok(PlaybackResult::Normal(bytes_written)) => {
            let bytes_written = bytes_written.min(bytes_to_play);
            *queued_bytes = queued_bytes.saturating_sub(bytes_written);
            if bytes_written < bytes_to_play {
                write_remainder.clear();
                write_remainder.extend_from_slice(&buffer[bytes_written..bytes_to_play]);
            } else {
                write_remainder.clear();
            }
            false
        }
        Ok(PlaybackResult::Stalled) => {
            if write_remainder.is_empty() {
                write_remainder.extend_from_slice(&buffer[0..bytes_to_play]);
            }
            if !was_stalled {
                warn!("PB: device stalled");
                if let Some((pcmdevice, io, buf_manager, bytes_per_frame, stall_zero_buf)) =
                    recover_on_first_stall
                {
                    pcmdevice
                        .drop()
                        .unwrap_or_else(|err| warn!("PB: Playback error {err:?}"));
                    pcmdevice
                        .prepare()
                        .unwrap_or_else(|err| warn!("PB: Playback error {err:?}"));
                    let stall_bytes = buf_manager.frames_to_stall() as usize * bytes_per_frame;
                    io.writei(&stall_zero_buf[..stall_bytes])
                        .unwrap_or_default();
                }
            }
            true
        }
        Err(msg) => {
            status_channel
                .send(StatusMessage::PlaybackError(msg.to_string()))
                .unwrap_or(());
            was_stalled
        }
    }
}

/// Set the playback pitch of a UAC2 gadget from a capture speed. The pitch is the reciprocal,
/// since it sets the playback clock. A failed write, for example when the gadget went away,
/// is logged and playback goes on.
fn write_playback_pitch(elem: &Elem, elval: &mut ElemValue, speed: f64) {
    elval.set_integer(0, (1_000_000.0 / speed) as i32);
    if let Err(err) = elem.write(elval) {
        warn!("Failed to set the gadget playback pitch: {err}");
    }
}

#[allow(clippy::too_many_arguments)]
fn run_playback_inner_loop<C>(
    rx_play: &rt_channel::Receiver<PlaybackDeviceMessage>,
    device_consumer: &mut C,
    pcmdevice: &alsa::PCM,
    io: &alsa::pcm::IO<u8>,
    buf_manager: &PlaybackBufferManager,
    status_channel_inner: &crossbeam_channel::Sender<StatusMessage>,
    buffer_fill: &Mutex<countertimer::DeviceBufferEstimator>,
    playback_stalled: &AtomicBool,
    playback_restarted: &AtomicBool,
    playback_drain_cancelled: &AtomicBool,
    samplerate: usize,
    chunksize: usize,
    channels: usize,
    bytes_per_sample: usize,
    pitch_elem: Option<Elem>,
) where
    C: Consumer<Item = u8> + Observer,
{
    let bytes_per_frame = channels * bytes_per_sample;
    let millis_per_frame: f32 = 1000.0 / samplerate as f32;
    let mut device_stalled = false;
    // Processing is paused. The device is not paused, it keeps running on silence like in
    // the other backends, and `paused` only quiets the log while that is expected.
    let mut paused = false;
    // Pre-allocate all buffers to avoid heap allocations on the RT thread.
    // Size buffer generously: the ring buffer can hold several chunks, so
    // available_bytes in prepare_playback_bytes can exceed one chunksize.
    let mut buffer = vec![0u8; 4 * chunksize * channels * bytes_per_sample];
    let mut sample_queue_bytes = 0usize;
    let mut write_remainder: Vec<u8> = Vec::with_capacity(chunksize * channels * bytes_per_sample);

    // Pre-allocate an ElemValue for pitch control writes, avoiding
    // snd_ctl_elem_value_malloc on the RT hot path.
    let mut pitch_elval = ElemValue::new(ElemType::Integer).ok();

    // Pre-allocate zero buffer for stall recovery writes, avoiding
    // heap allocation on the RT thread during error recovery.
    let silence_buf = vec![0u8; buf_manager.data.buffersize() as usize * bytes_per_frame];

    let mut end_of_stream = false;
    let mut channel_disconnected = false;
    // The device starts out empty, and runs on silence until the first data arrives,
    // without warning about it, like after a stall.
    let mut playback_interrupted = true;

    loop {
        let available_bytes = sample_queue_bytes.min(device_consumer.occupied_len());
        let have_data = available_bytes >= bytes_per_frame || !write_remainder.is_empty();

        if have_data {
            let resumed = playback_interrupted;
            if playback_interrupted {
                info!("PB: Normal playback resumes");
                playback_interrupted = false;
            }
            paused = false;
            // Drain pending messages non-blocking to keep sample_queue_bytes up to date.
            // The device paces the loop via play_buffer's internal pcmdevice.wait(),
            // so we only need try_recv here - no blocking required.
            let mut stop_requested = false;
            while !end_of_stream && !channel_disconnected {
                match rx_play.try_recv() {
                    Ok(PlaybackDeviceMessage::Data(bytes)) => {
                        sample_queue_bytes = sample_queue_bytes.saturating_add(bytes);
                    }
                    Ok(PlaybackDeviceMessage::Pause) => {
                        paused = true;
                    }
                    Ok(PlaybackDeviceMessage::SetPitch(speed)) => {
                        if let Some(elem_uac2_gadget) = &pitch_elem
                            && let Some(ref mut elval) = pitch_elval
                        {
                            write_playback_pitch(elem_uac2_gadget, elval, speed);
                        }
                    }
                    Ok(PlaybackDeviceMessage::EndOfStream) => {
                        end_of_stream = true;
                    }
                    Ok(PlaybackDeviceMessage::Stop) => {
                        let drop_res = pcmdevice.drop();
                        trace!("pcm_drop result {drop_res:?}");
                        stop_requested = true;
                        break;
                    }
                    Err(rt_channel::TryRecvError::Empty) => break,
                    Err(rt_channel::TryRecvError::Disconnected) => {
                        channel_disconnected = true;
                    }
                }
            }
            if stop_requested {
                break;
            }

            // The device kept running on silence while there was no data, and the level
            // would resume at whatever was left of it. Top it up to the target, the way a
            // restart after an underrun does.
            if resumed && pcmdevice.state_raw() == alsa_sys::SND_PCM_STATE_RUNNING as i32 {
                prime_playback_delay(
                    pcmdevice,
                    io,
                    millis_per_frame,
                    bytes_per_frame,
                    sample_queue_bytes / bytes_per_frame,
                    buf_manager,
                    &silence_buf,
                    playback_restarted,
                )
                .unwrap_or_else(|err| warn!("PB: Playback error {err:?}"));
            }

            let available_bytes = sample_queue_bytes.min(device_consumer.occupied_len());
            let bytes_to_play = match prepare_playback_bytes(
                &mut buffer,
                &write_remainder,
                available_bytes,
                bytes_per_frame,
                |dst| {
                    device_consumer.pop_slice(dst);
                },
            ) {
                Some(n) => n,
                None => {
                    // Not enough data in the ring buffer for a full frame.
                    // Write silence to keep the device running, like WASAPI.
                    debug!("PB: Not enough data for a full frame, writing silence");
                    let silence_bytes = chunksize * bytes_per_frame;
                    buffer[..silence_bytes].fill(0);
                    silence_bytes
                }
            };

            let playback_res = play_buffer(
                &buffer[0..bytes_to_play],
                pcmdevice,
                io,
                millis_per_frame,
                bytes_per_frame,
                sample_queue_bytes / bytes_per_frame,
                buf_manager,
                &silence_buf,
                playback_restarted,
            );
            let was_stalled = device_stalled;
            device_stalled = apply_playback_write_result(
                playback_res,
                bytes_to_play,
                &buffer,
                &mut sample_queue_bytes,
                &mut write_remainder,
                device_stalled,
                status_channel_inner,
                Some((pcmdevice, io, buf_manager, bytes_per_frame, &silence_buf)),
            );
            if device_stalled {
                playback_stalled.store(true, Ordering::Release);
                // The device is not consuming frames, so estimates of its buffer level
                // would decay to zero and wind up the rate controller.
                if let Some(mut est) = buffer_fill.try_lock() {
                    est.invalidate();
                }
            } else if was_stalled {
                info!("PB: device resumed normal operation");
                // The device buffer and the ring buffer accumulated outdated samples
                // while the device was stalled. Drop them so playback restarts from Prepared
                // at the target level. Otherwise the rate controller sees a bunch of extra
                // samples and its integral goes up.
                pcmdevice
                    .drop()
                    .unwrap_or_else(|err| warn!("PB: Playback error {err:?}"));
                pcmdevice
                    .prepare()
                    .unwrap_or_else(|err| warn!("PB: Playback error {err:?}"));
                let stale_bytes = sample_queue_bytes.min(device_consumer.occupied_len());
                debug!("PB: dropping {stale_bytes}b to resume from current samples");
                device_consumer.skip(stale_bytes);
                sample_queue_bytes -= stale_bytes;
                write_remainder.clear();
                // The device is now empty, and the outer thread has dropped everything since
                // the stall. Start it on silence without warning about it, and top it up to
                // the target when data arrives, like after a gap in the data.
                playback_interrupted = true;
                // Only after the skip, so that the first chunk let through is not dropped
                // with the stale ones.
                playback_stalled.store(false, Ordering::Release);
            }
            if device_stalled && (end_of_stream || channel_disconnected) {
                // A stalled device will not take what is left, and waiting for it would
                // keep the thread from ever ending. Drop it instead of draining.
                let status = if channel_disconnected {
                    StatusMessage::PlaybackError("Playback inner queue disconnected".to_string())
                } else {
                    StatusMessage::PlaybackError(STALLED_AT_END_OF_STREAM.to_string())
                };
                status_channel_inner.send(status).unwrap_or(());
                pcmdevice.drop().unwrap_or_default();
                break;
            }

            // Update the buffer level estimator after each write (like WASAPI).
            // This lets the outer thread interpolate accurate fill levels between updates.
            if !device_stalled
                && pcmdevice.state_raw() == alsa_sys::SND_PCM_STATE_RUNNING as i32
                && let Ok(avail) = pcmdevice.avail()
            {
                let delay = buf_manager.current_delay(avail) as usize;
                let ring_frames = device_consumer.occupied_len() / bytes_per_frame;
                if let Some(mut est) = buffer_fill.try_lock() {
                    est.add(delay + ring_frames);
                }
            }
        } else if end_of_stream || channel_disconnected {
            // All queued data has been written to the device.
            let status = if channel_disconnected {
                pcmdevice.drain().unwrap_or_default();
                StatusMessage::PlaybackError("Playback inner queue disconnected".to_string())
            } else if device_stalled {
                StatusMessage::PlaybackError(STALLED_AT_END_OF_STREAM.to_string())
            } else if let Err(err) = drain_playback(pcmdevice, samplerate, playback_drain_cancelled)
            {
                StatusMessage::PlaybackError(err.to_string())
            } else {
                StatusMessage::PlaybackDone
            };
            status_channel_inner.send(status).unwrap_or(());
            break;
        } else {
            // No data available yet. Wait for the next message, but only for half the time
            // the device can play on what it has before it runs low, so that silence can
            // be written in time. Half, since a device that updates its position once per
            // period reports up to a period too much. A busy loop here would keep a core
            // fully loaded at real time priority, and starve everything else on that core.
            let low_delay_threshold = buf_manager.data.periodsize().max(1) as usize;
            let wait = running_device_delay(pcmdevice, buf_manager)
                .filter(|delay| *delay > low_delay_threshold)
                .map(|delay| {
                    Duration::from_secs_f32(
                        0.5 * (delay - low_delay_threshold) as f32 * millis_per_frame / 1000.0,
                    )
                })
                .unwrap_or_default();
            match rx_play.recv_timeout(wait) {
                Ok(PlaybackDeviceMessage::Data(bytes)) => {
                    sample_queue_bytes = sample_queue_bytes.saturating_add(bytes);
                }
                Ok(PlaybackDeviceMessage::Pause) => {
                    paused = true;
                }
                Ok(PlaybackDeviceMessage::SetPitch(speed)) => {
                    if let Some(elem_uac2_gadget) = &pitch_elem
                        && let Some(ref mut elval) = pitch_elval
                    {
                        write_playback_pitch(elem_uac2_gadget, elval, speed);
                    }
                }
                Ok(PlaybackDeviceMessage::EndOfStream) => {
                    end_of_stream = true;
                }
                Ok(PlaybackDeviceMessage::Stop) => {
                    let drop_res = pcmdevice.drop();
                    trace!("pcm_drop result {drop_res:?}");
                    break;
                }
                Err(rt_channel::RecvTimeoutError::Timeout) => {
                    // Only write silence if the device buffer is running low.
                    // The ALSA device buffer may still have plenty of valid audio
                    // even though the ring buffer is momentarily empty (the non-RT
                    // outer thread can be slightly late delivering data).
                    // Writing silence into a healthy buffer corrupts the audio stream
                    // with audible gaps.
                    let buffer_low = running_device_delay(pcmdevice, buf_manager)
                        .is_none_or(|delay| delay < low_delay_threshold);
                    if buffer_low {
                        if !playback_interrupted {
                            if paused {
                                debug!("PB: Processing paused, playing silence");
                            } else {
                                warn!("PB: Playback interrupted, no data available");
                            }
                            playback_interrupted = true;
                        }
                        let silence_bytes = chunksize * bytes_per_frame;
                        buffer[..silence_bytes].fill(0);
                        let _ = play_buffer(
                            &buffer[..silence_bytes],
                            pcmdevice,
                            io,
                            millis_per_frame,
                            bytes_per_frame,
                            // The silence about to be written counts as queued, like a
                            // chunk of data does.
                            chunksize,
                            buf_manager,
                            &silence_buf,
                            playback_restarted,
                        );
                    }
                }
                Err(rt_channel::RecvTimeoutError::Disconnected) => {
                    channel_disconnected = true;
                }
            }
        }
    }
}

/// Play a buffer.
#[allow(clippy::too_many_arguments)]
fn play_buffer(
    buffer: &[u8],
    pcmdevice: &alsa::PCM,
    io: &alsa::pcm::IO<u8>,
    millis_per_frame: f32,
    bytes_per_frame: usize,
    queued_frames: usize,
    buf_manager: &PlaybackBufferManager,
    silence_buf: &[u8],
    playback_restarted: &AtomicBool,
) -> Res<PlaybackResult> {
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
        prime_playback_delay(
            pcmdevice,
            io,
            millis_per_frame,
            bytes_per_frame,
            queued_frames,
            buf_manager,
            silence_buf,
            playback_restarted,
        )?;
    } else if playback_state == alsa_sys::SND_PCM_STATE_SUSPENDED as i32 {
        recover_suspended_pcm(pcmdevice, "PB")?;
        prime_playback_delay(
            pcmdevice,
            io,
            millis_per_frame,
            bytes_per_frame,
            queued_frames,
            buf_manager,
            silence_buf,
            playback_restarted,
        )?;
    } else if playback_state == alsa_sys::SND_PCM_STATE_PREPARED as i32 {
        info!("PB: Starting playback from Prepared state");
        prime_playback_delay(
            pcmdevice,
            io,
            millis_per_frame,
            bytes_per_frame,
            queued_frames,
            buf_manager,
            silence_buf,
            playback_restarted,
        )?;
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
    // Use a timeout based on the full device buffer size, not the current write size.
    // A write-size-based timeout is too tight when the buffer is nearly full
    // (e.g. after stall recovery), causing spurious timeouts and cascading stalls.
    // The buffer-based timeout gives the device enough time to drain at least
    // avail_min frames from a full buffer, which is the worst-case normal scenario.
    let mut timeout_millis = (2.0 * millis_per_frame * buf_manager.data.buffersize() as f32) as u32;
    if timeout_millis < 20 {
        timeout_millis = 20;
    }
    trace!("PB: pcmdevice.wait with timeout {timeout_millis} ms");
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
        Err(err) => {
            if recover_playback_error(
                pcmdevice,
                err,
                "PB: wait underrun, trying to recover",
                "PB: wait interrupted by suspend, trying to recover",
                "PB: device failed while waiting for available buffer space",
                false,
            )? {
                prime_playback_delay(
                    pcmdevice,
                    io,
                    millis_per_frame,
                    bytes_per_frame,
                    queued_frames,
                    buf_manager,
                    silence_buf,
                    playback_restarted,
                )?;
            }
        }
    }

    //trace!("Delay BEFORE writing {} is {:?} frames",  buffer.len() / bytes_per_frame, pcmdevice.status().ok().map(|status| status.get_delay()));
    match io.writei(buffer) {
        Ok(frames_written) => {
            //trace!("Delay AFTER writing {} is {:?} frames", frames_written, pcmdevice.status().ok().map(|status| status.get_delay()));
            trace!("PB: wrote {frames_written} frames out of requested {frames_to_write}");
            Ok(PlaybackResult::Normal(frames_written * bytes_per_frame))
        }
        Err(err) => match Errno::from_raw(err.errno()) {
            Errno::EAGAIN => {
                trace!("PB: encountered EAGAIN error on write, trying later");
                Ok(PlaybackResult::Normal(0))
            }
            _ => {
                if recover_playback_error(
                    pcmdevice,
                    err,
                    "PB: write underrun, trying to recover",
                    "PB: write interrupted by suspend, trying to recover",
                    "PB: write failed",
                    true,
                )? {
                    prime_playback_delay(
                        pcmdevice,
                        io,
                        millis_per_frame,
                        bytes_per_frame,
                        queued_frames,
                        buf_manager,
                        silence_buf,
                        playback_restarted,
                    )?;
                }
                Ok(PlaybackResult::Normal(0))
            }
        },
    }
}

/// Capture a buffer.
#[allow(clippy::too_many_arguments)]
fn capture_buffer(
    buffer: &mut [u8],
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
) -> Res<(CaptureResult, usize)> {
    if SHUTDOWN_REQUESTED.load(std::sync::atomic::Ordering::Relaxed) {
        return Ok((CaptureResult::Done, 0));
    }
    ensure_capture_running(pcmdevice)?;
    // `frames_to_read` is counted on the capture side, so the wait timeout must be
    // derived from the capture rate and not the pipeline rate.
    let millis_per_chunk = 1000.0 * frames_to_read as f32 / params.capture_samplerate as f32;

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
            return Ok((CaptureResult::Done, 0));
        }
        let poll_slice_millis = remaining_timeout_millis.min(20);
        match fds.wait(poll_slice_millis as i32) {
            Ok(pollresult) => {
                if pollresult.poll_res == 0 {
                    if remaining_timeout_millis <= poll_slice_millis {
                        debug!("Capture wait timed out after {timeout_millis} ms, device stalled");
                        return Ok((CaptureResult::Stalled, 0));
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
                            CaptureResult::Done => return Ok((event_result, 0)),
                            CaptureResult::Stalled => debug!("Capture device is stalled"),
                            CaptureResult::Normal => {}
                        };
                    }
                    if let Some(h) = hctl {
                        let ev = h.handle_events()?;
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
                    warn!("Capture: wait interrupted by suspend, trying to recover. Error: {err}");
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
        return Ok((CaptureResult::Done, 0));
    }
    match io.readi(buffer) {
        Ok(frames_read) => {
            let bytes_read = frames_read * params.bytes_per_frame;
            if frames_read == 0 {
                debug!("Capture read returned 0 frames, device stalled");
                Ok((CaptureResult::Stalled, 0))
            } else {
                trace!("Capture read {frames_read} frames");
                Ok((CaptureResult::Normal, bytes_read))
            }
        }
        Err(err) => match Errno::from_raw(err.errno()) {
            Errno::EIO => {
                warn!("Capture: read failed with error: {err}");
                Err(Box::new(err))
            }
            Errno::EAGAIN => {
                trace!("Capture: encountered EAGAIN error on read, trying later");
                Ok((CaptureResult::Normal, 0))
            }
            Errno::EPIPE => {
                warn!("Capture: read overrun, trying to recover. Error: {err}");
                restart_capture_pcm(pcmdevice)?;
                Ok((CaptureResult::Normal, 0))
            }
            Errno::ESTRPIPE => {
                warn!("Capture: read interrupted by suspend, trying to recover. Error: {err}");
                resume_capture_pcm(pcmdevice)?;
                Ok((CaptureResult::Normal, 0))
            }
            _ => {
                warn!("Capture failed, error: {err}");
                Err(Box::new(err))
            }
        },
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

fn send_playback_device_message(
    channel: &rt_channel::Sender<PlaybackDeviceMessage>,
    msg: PlaybackDeviceMessage,
) -> bool {
    let is_droppable = matches!(
        msg,
        PlaybackDeviceMessage::Data(_) | PlaybackDeviceMessage::SetPitch(_)
    );
    let mut pending = msg;
    loop {
        match channel.send_timeout(pending, std::time::Duration::from_millis(20)) {
            Ok(()) => return true,
            Err(rt_channel::SendTimeoutError::Timeout(msg)) => {
                if is_droppable && SHUTDOWN_REQUESTED.load(std::sync::atomic::Ordering::Relaxed) {
                    trace!("Playback: inner queue full during shutdown, dropping message");
                    return true;
                }
                pending = msg;
            }
            Err(rt_channel::SendTimeoutError::Disconnected(_)) => return false,
        }
    }
}

fn nbr_capture_frames(resampler: &Option<ChunkResampler>, capture_frames: usize) -> usize {
    if let Some(resampl) = &resampler {
        resampl.resampler.input_frames_next()
    } else {
        capture_frames
    }
}

/// Sent by an inner device thread once the device is open, with the negotiated sample format
/// and, when the device has a pitch control for rate adjust, the speed that control is at.
/// The control keeps its value between sessions, and the rate controller starts from it.
enum AlsaThreadState {
    Ready(BinarySampleFormat, Option<f64>),
    Error(String),
}

enum PlaybackDeviceMessage {
    Data(usize),
    Pause,
    EndOfStream,
    Stop,
    SetPitch(f64),
}

/// Commands from the outer capture thread to the inner one, which owns the pitch control.
enum CaptureDeviceCommand {
    Exit,
    /// The capture clock speed to set.
    SetPitch(f64),
}

enum CaptureDeviceMessage {
    Data {
        chunk_nbr: usize,
        nbr_bytes: usize,
        /// The frames pushed to the ring buffer so far, and when the device captured the last
        /// of them. `None` when nothing was pushed.
        captured: Option<(u64, Instant)>,
    },
    EndOfStream,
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

        let handle = thread::Builder::new()
            .name("AlsaPlayback".to_string())
            .spawn(move || {
                let channel_capacity = 8 * 1024 / chunksize + 3;
                debug!("Using a playback channel capacity of {channel_capacity} chunks.");
                let (tx_dev, rx_dev) = rt_channel::bounded(channel_capacity);
                let (tx_state_dev, rx_state_dev) = crossbeam_channel::bounded(0);

                let ringbuffer_bytes_per_sample = conf_sample_format
                    .map(|format| format.to_binary_format().bytes_per_sample())
                    .unwrap_or(std::mem::size_of::<f64>());
                let ringbuffer_frame_capacity = target_level.max(3 * chunksize) + 4 * chunksize;
                let ringbuffer = HeapRb::<u8>::new(
                    channels * ringbuffer_bytes_per_sample * ringbuffer_frame_capacity,
                );
                let (mut device_producer, mut device_consumer) = ringbuffer.split();

                let status_channel_inner = status_channel.clone();
                let buffer_fill = Arc::new(Mutex::new(
                    countertimer::DeviceBufferEstimator::new(samplerate, chunksize),
                ));
                let buffer_fill_inner = buffer_fill.clone();
                // Set by the inner thread while the device is stalled. It is kept apart from
                // the buffer estimate, which only exists for rate adjust and must not decide
                // whether audio is played.
                let playback_stalled = Arc::new(AtomicBool::new(false));
                let playback_stalled_inner = playback_stalled.clone();
                // Set by the inner thread every time it restarts the device.
                let playback_restarted = Arc::new(AtomicBool::new(false));
                let playback_restarted_inner = playback_restarted.clone();
                let processing_params_inner = processing_params.clone();

                let innerhandle = match thread::Builder::new()
                    .name("AlsaPlaybackInner".to_string())
                    .spawn(move || {
                        let mut buf_manager =
                            PlaybackBufferManager::new(chunksize as Frames, target_level as Frames);
                        match open_pcm(
                            devname,
                            samplerate as u32,
                            channels as u32,
                            &conf_sample_format,
                            &mut buf_manager,
                            false,
                        ) {
                            Ok((pcmdevice, sample_format)) => {
                                let binary_format = sample_format.to_binary_format();
                                // Looked up before reporting ready, so the outer thread knows
                                // whether rate adjust goes to the device or to capture.
                                let pitch_hctl = pcmdevice
                                    .info()
                                    .ok()
                                    .and_then(|info| open_card_hctl(info.get_card(), false));
                                let pitch_elem = pitch_hctl
                                    .as_ref()
                                    .and_then(|h| find_playback_pitch(h, &pcmdevice));
                                // The pitch is the reciprocal of the capture speed.
                                let pitch_speed = pitch_elem.as_ref().map(|elem| {
                                    elem.read()
                                        .ok()
                                        .and_then(|v| v.get_integer(0))
                                        .filter(|v| *v > 0)
                                        .map_or(1.0, |v| 1_000_000.0 / v as f64)
                                });
                                tx_state_dev
                                    .send(AlsaThreadState::Ready(binary_format, pitch_speed))
                                    .unwrap_or(());

                                let io = pcmdevice.io_bytes();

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
                                run_playback_inner_loop(
                                    &rx_dev,
                                    &mut device_consumer,
                                    &pcmdevice,
                                    &io,
                                    &buf_manager,
                                    &status_channel_inner,
                                    &buffer_fill_inner,
                                    &playback_stalled_inner,
                                    &playback_restarted_inner,
                                    &processing_params_inner.playback_drain_cancelled,
                                    samplerate,
                                    chunksize,
                                    channels,
                                    binary_format.bytes_per_sample(),
                                    pitch_elem,
                                );

                                if let Some(h) = thread_handle {
                                    match demote_current_thread_from_real_time(h) {
                                        Ok(_) => {
                                            debug!(
                                                "Playback inner thread returned to normal priority."
                                            )
                                        }
                                        Err(_) => {
                                            warn!(
                                                "Could not bring the inner playback thread back to normal priority."
                                            )
                                        }
                                    };
                                }
                            }
                            Err(err) => {
                                tx_state_dev
                                    .send(AlsaThreadState::Error(err.to_string()))
                                    .unwrap_or(());
                            }
                        }
                    }) {
                    Ok(handle) => handle,
                    Err(err) => {
                        status_channel
                            .send(StatusMessage::PlaybackError(err.to_string()))
                            .unwrap_or(());
                        barrier.wait();
                        return;
                    }
                };

                match rx_state_dev.recv() {
                    Ok(AlsaThreadState::Ready(binary_format, pitch_speed)) => {
                        let pitch_supported = pitch_speed.is_some();
                        status_channel
                            .send(StatusMessage::PlaybackReady)
                            .unwrap_or(());
                        barrier.wait();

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
                        let clipped_counter = playback_status.read().clipped_samples.clone();
                        let mut buf =
                            vec![0u8; channels * chunksize * binary_format.bytes_per_sample()];

                        let mut rate_reporter = RateAdjustReporter::new(
                            samplerate,
                            adjust_period,
                            target_level,
                            adjust_enabled,
                            processing_params,
                        );
                        if let Some(speed) = pitch_speed {
                            rate_reporter.playback_clock_speed(speed);
                        }
                        let mut feeder = RingBufferFeeder::new(chunksize, samplerate);
                        let mut backlog_trimmer = BacklogTrimmer::new(
                            trim_backlog,
                            target_level,
                            chunksize,
                            samplerate,
                        );

                        loop {
                            match channel.recv() {
                                Ok(AudioMessage::Audio(chunk)) => {
                                    if playback_restarted.swap(false, Ordering::AcqRel) {
                                        on_playback_restart(
                                            &mut backlog_trimmer,
                                            &mut rate_reporter,
                                        );
                                    }
                                    let estimate =
                                        buffer_fill.try_lock().map(|b| b.checked_estimate());
                                    let latency = chunk.capture_to_send();
                                    let queued_frames = channel.len() * chunksize;
                                    let level = match estimate {
                                        Some(countertimer::BufferEstimate::Level(frames)) => {
                                            Some(frames + queued_frames)
                                        }
                                        _ => None,
                                    };
                                    if backlog_trimmer.drop_chunk(level) {
                                        // The levels measured with the backlog in place would
                                        // push rate adjust the wrong way.
                                        rate_reporter.interrupt();
                                        continue;
                                    }
                                    if let Some(speed) = rate_reporter.update_from_estimate(
                                        estimate,
                                        queued_frames,
                                        latency,
                                        &playback_status,
                                    ) {
                                        if pitch_supported {
                                            let _ = send_playback_device_message(
                                                &tx_dev,
                                                PlaybackDeviceMessage::SetPitch(speed.clock),
                                            );
                                        } else {
                                            status_channel
                                                .send(StatusMessage::SetSpeed(speed))
                                                .unwrap_or(());
                                        }
                                    }
                                    if playback_stalled.load(Ordering::Acquire) {
                                        // Playback is stalled. Drop the chunk, like the non-threaded
                                        // backend drains its channel while stalled. Waiting for room
                                        // in the full ring buffer would hold up the whole pipeline,
                                        // and the backlog would then be played after the device resumes.
                                        continue;
                                    }

                                    chunk.update_stats(&mut chunk_stats);
                                    crate::push_playback_audio_buffer(&playback_status, &chunk);
                                    let conversion_result =
                                        chunk_to_buffer_rawbytes(chunk, &mut buf, &binary_format);
                                    crate::update_playback_signal_status(
                                        &playback_status,
                                        &chunk_stats,
                                        &mut rms_values,
                                        &mut peak_values,
                                        conversion_result.1,
                                        &clipped_counter,
                                    );

                                    let bytes_to_write = conversion_result.0;
                                    if !feeder.push(&mut device_producer, &buf[0..bytes_to_write])
                                    {
                                        continue;
                                    }
                                    if !send_playback_device_message(
                                        &tx_dev,
                                        PlaybackDeviceMessage::Data(bytes_to_write),
                                    ) {
                                        status_channel
                                            .send(StatusMessage::PlaybackError(
                                                "Playback inner queue closed".to_string(),
                                            ))
                                            .unwrap_or(());
                                        break;
                                    }
                                }
                                Ok(AudioMessage::Pause) => {
                                    rate_reporter.interrupt();
                                    let _ = send_playback_device_message(
                                        &tx_dev,
                                        PlaybackDeviceMessage::Pause,
                                    );
                                }
                                Ok(AudioMessage::EndOfStream) => {
                                    let msg = if SHUTDOWN_REQUESTED
                                        .load(std::sync::atomic::Ordering::Relaxed)
                                    {
                                        PlaybackDeviceMessage::Stop
                                    } else {
                                        PlaybackDeviceMessage::EndOfStream
                                    };
                                    let _ = send_playback_device_message(&tx_dev, msg);
                                    break;
                                }
                                Err(err) => {
                                    status_channel
                                        .send(StatusMessage::PlaybackError(err.to_string()))
                                        .unwrap_or(());
                                    let msg = if SHUTDOWN_REQUESTED
                                        .load(std::sync::atomic::Ordering::Relaxed)
                                    {
                                        PlaybackDeviceMessage::Stop
                                    } else {
                                        PlaybackDeviceMessage::EndOfStream
                                    };
                                    let _ = send_playback_device_message(&tx_dev, msg);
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
                    }
                    Ok(AlsaThreadState::Error(err)) => {
                        status_channel
                            .send(StatusMessage::PlaybackError(err))
                            .unwrap_or(());
                        barrier.wait();
                    }
                    Err(err) => {
                        status_channel
                            .send(StatusMessage::PlaybackError(err.to_string()))
                            .unwrap_or(());
                        barrier.wait();
                    }
                }
                innerhandle.join().unwrap_or(());
            })?;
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

        let handle = thread::Builder::new()
            .name("AlsaCapture".to_string())
            .spawn(move || {
                let mut resampler = new_resampler(
                    &resampler_config,
                    channels,
                    samplerate,
                    capture_samplerate,
                    chunksize,
                    processing_params.clone(),
                );
                let channel_capacity = if let Some(resamp) = &resampler {
                    let max_input_frames = resamp.resampler.input_frames_max();
                    32 * (chunksize + max_input_frames) / 1024 + 10
                } else {
                    32 * chunksize / 1024 + 10
                };

                let (tx_dev, rx_dev) = rt_channel::bounded(channel_capacity);
                let (tx_inner_command, rx_inner_command) = crossbeam_channel::bounded(32);
                let (tx_state_dev, rx_state_dev) = crossbeam_channel::bounded(0);
                let (tx_start_inner, rx_start_inner) = crossbeam_channel::bounded(0);

                let buffer_capacity_frames = if let Some(resamp) = &resampler {
                    resamp.resampler.input_frames_max()
                } else {
                    chunksize
                };
                let ringbuffer =
                    HeapRb::<u8>::new(channels * 4 * (2 * buffer_capacity_frames + 2048));
                let (mut device_producer, mut device_consumer) = ringbuffer.split();

                let status_channel_inner = status_channel.clone();
                let capture_status_inner = capture_status.clone();
                let processing_params_inner = processing_params.clone();

                let innerhandle = match thread::Builder::new()
                    .name("AlsaCaptureInner".to_string())
                    .spawn(move || {
                        let mut buf_manager = CaptureBufferManager::new(
                            chunksize as Frames,
                            samplerate as f32 / capture_samplerate as f32,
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
                                let binary_format = sample_format.to_binary_format();

                                let pcminfo = match pcmdevice.info() {
                                    Ok(info) => info,
                                    Err(err) => {
                                        tx_state_dev
                                            .send(AlsaThreadState::Error(err.to_string()))
                                            .unwrap_or(());
                                        return;
                                    }
                                };
                                let fds = match pcmdevice.get() {
                                    Ok(fds) => fds,
                                    Err(err) => {
                                        tx_state_dev
                                            .send(AlsaThreadState::Error(err.to_string()))
                                            .unwrap_or(());
                                        return;
                                    }
                                };
                                let card = pcminfo.get_card();
                                let device = pcminfo.get_device();
                                let subdevice = pcminfo.get_subdevice();

                                let hctl = open_card_hctl(card, true);
                                let ctl = open_card_ctl(card, true);

                                // Looked up before reporting ready, so the outer thread knows
                                // whether rate adjust goes to the device or to the resampler.
                                let mut element_loopback: Option<ElemData> = None;
                                let mut element_uac2_gadget: Option<ElemData> = None;
                                if let Some(h) = &hctl {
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
                                }
                                // Both read the inverse of how SetSpeed writes them.
                                let pitch_speed = if let Some(elem) = &element_loopback {
                                    Some(
                                        elem.read_as_int()
                                            .filter(|v| *v > 0)
                                            .map_or(1.0, |v| 100_000.0 / v as f64),
                                    )
                                } else {
                                    element_uac2_gadget.as_ref().map(|elem| {
                                        elem.read_as_int()
                                            .map_or(1.0, |v| v as f64 / 1_000_000.0)
                                    })
                                };
                                if let Some(speed) = pitch_speed {
                                    debug!("Capture clock speed is {speed} at start.");
                                    processing_params_inner.set_capture_clock_speed(speed);
                                }

                                tx_state_dev
                                    .send(AlsaThreadState::Ready(binary_format, pitch_speed))
                                    .unwrap_or(());
                                if rx_start_inner.recv().is_err() {
                                    return;
                                }

                                let io = pcmdevice.io_bytes();
                                let store_bytes_per_sample = binary_format.bytes_per_sample();
                                let bytes_per_frame = channels * store_bytes_per_sample;
                                let capture_bytes = chunksize * bytes_per_frame;
                                let capture_frames = chunksize as Frames;
                                let mut buffer = vec![0u8; capture_bytes];
                                // Read one period per wake, and leave anything beyond it in the
                                // device. Reading everything empties the device, and the next
                                // wake then depends on a whole period having arrived. A device
                                // whose position moves in coarse steps, such as the Loopback
                                // with its jiffies timer, can show a little less than that at a
                                // period tick, and then the wake waits for the next one.
                                // What is left behind keeps the next wake clear of that.
                                let read_bytes = (buf_manager.data.periodsize().max(1) as usize)
                                    .min(chunksize)
                                    * bytes_per_frame;
                                let mut chunk_nbr = 0usize;
                                let mut ring_full = false;
                                let mut pushed_frames = 0u64;

                                let nbr_pcm_fds = fds.len();
                                let mut file_descriptors = FileDescriptors { fds, nbr_pcm_fds };

                                let mut capture_elements = CaptureElements::default();

                                let mut cap_params = CaptureParams {
                                    channels,
                                    sample_format: binary_format,
                                    silence_timeout,
                                    silence_threshold,
                                    chunksize,
                                    store_bytes_per_sample,
                                    bytes_per_frame,
                                    samplerate,
                                    capture_samplerate,
                                    async_src,
                                    rate_adjust,
                                    capture_status: capture_status_inner,
                                    stop_on_rate_change,
                                    rate_measure_interval,
                                    stop_on_inactive,
                                    link_volume_control,
                                    link_mute_control,
                                    linked_mute_value: None,
                                    linked_volume_value: None,
                                };

                                if let Some(h) = &hctl {
                                    match h.get() {
                                        Ok(ctl_fds) => file_descriptors.fds.extend(ctl_fds.iter()),
                                        Err(err) => warn!(
                                            "Unable to get HCtl poll descriptors for card {card}: {err}"
                                        ),
                                    }

                                    capture_elements.find_elements(
                                        h,
                                        device,
                                        subdevice,
                                        &cap_params.link_volume_control,
                                        &cap_params.link_mute_control,
                                    );
                                    if let Some(c) = &ctl {
                                        if let Some(ref vol_elem) = capture_elements.volume {
                                            let vol_db = vol_elem.read_volume_in_db(c);
                                            if let Some(vol) = vol_db {
                                                cap_params.linked_volume_value = Some(vol);
                                                status_channel_inner
                                                    .send(StatusMessage::SetVolume(vol))
                                                    .unwrap_or_default();
                                            }
                                        }
                                        if let Some(ref mute_elem) = capture_elements.mute {
                                            let active = mute_elem.read_as_bool();
                                            if let Some(active_val) = active {
                                                cap_params.linked_mute_value = Some(!active_val);
                                                status_channel_inner
                                                    .send(StatusMessage::SetMute(!active_val))
                                                    .unwrap_or_default();
                                            }
                                        }
                                    }
                                }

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

                                loop {
                                    match rx_inner_command.try_recv() {
                                        Ok(CaptureDeviceCommand::Exit) => {
                                            status_channel_inner
                                                .send(StatusMessage::CaptureDone)
                                                .unwrap_or(());
                                            tx_dev
                                                .send(CaptureDeviceMessage::EndOfStream)
                                                .unwrap_or(());
                                            break;
                                        }
                                        Ok(CaptureDeviceCommand::SetPitch(speed)) => {
                                            if let Some(elem_loopback) = &element_loopback {
                                                elem_loopback
                                                    .write_as_int((100_000.0 / speed) as i32);
                                            } else if let Some(elem_uac2_gadget) =
                                                &element_uac2_gadget
                                            {
                                                elem_uac2_gadget
                                                    .write_as_int((speed * 1_000_000.0) as i32);
                                            }
                                        }
                                        Err(crossbeam_channel::TryRecvError::Empty) => {}
                                        Err(crossbeam_channel::TryRecvError::Disconnected) => {
                                            tx_dev
                                                .send(CaptureDeviceMessage::EndOfStream)
                                                .unwrap_or(());
                                            break;
                                        }
                                    }

                                    let capture_res = capture_buffer(
                                        &mut buffer[..read_bytes],
                                        &pcmdevice,
                                        &io,
                                        capture_frames as usize,
                                        &mut file_descriptors,
                                        &ctl,
                                        &hctl,
                                        &capture_elements,
                                        &status_channel_inner,
                                        &mut cap_params,
                                        &processing_params_inner,
                                    );

                                    match capture_res {
                                        // Nothing read after recovering from an overrun, or on EAGAIN.
                                        // This is not a stall, so just read again.
                                        Ok((CaptureResult::Normal, 0)) => continue,
                                        Ok((CaptureResult::Normal, bytes_read)) => {
                                            let pushed_bytes =
                                                device_producer.push_slice(&buffer[0..bytes_read]);
                                            if pushed_bytes < bytes_read {
                                                if !ring_full {
                                                    warn!(
                                                        "Capture ring buffer is full, dropping samples"
                                                    );
                                                    ring_full = true;
                                                }
                                                trace!(
                                                    "Capture ring buffer is full, dropped {} out of {} bytes",
                                                    bytes_read - pushed_bytes,
                                                    bytes_read
                                                );
                                            } else {
                                                ring_full = false;
                                            }
                                            // What did not fit was the newest part of the read.
                                            let dropped_frames = (bytes_read - pushed_bytes)
                                                / cap_params.bytes_per_frame;
                                            // Only rate adjust needs the capture time, and it
                                            // costs a call to the driver.
                                            let read_end = if cap_params.rate_adjust {
                                                capture_time(&pcmdevice, capture_samplerate)
                                            } else {
                                                Instant::now()
                                            };
                                            let last_pushed = read_end
                                                .checked_sub(Duration::from_secs_f64(
                                                    dropped_frames as f64
                                                        / capture_samplerate as f64,
                                                ))
                                                .unwrap_or(read_end);
                                            pushed_frames +=
                                                (pushed_bytes / cap_params.bytes_per_frame) as u64;
                                            if tx_dev
                                                .try_send(CaptureDeviceMessage::Data {
                                                    chunk_nbr,
                                                    nbr_bytes: pushed_bytes,
                                                    captured: Some((pushed_frames, last_pushed)),
                                                })
                                                .is_err()
                                            {
                                                trace!(
                                                    "Capture notification channel full, dropped notification for chunk {chunk_nbr} with {pushed_bytes} bytes"
                                                );
                                            }
                                        }
                                        Ok((CaptureResult::Stalled, _)) => {
                                            debug!("Capture device stalled, no data received");
                                            tx_dev
                                                .try_send(CaptureDeviceMessage::Data {
                                                    chunk_nbr,
                                                    nbr_bytes: 0,
                                                    captured: None,
                                                })
                                                .unwrap_or_default();
                                        }
                                        Ok((CaptureResult::Done, _)) => {
                                            status_channel_inner
                                                .send(StatusMessage::CaptureDone)
                                                .unwrap_or(());
                                            tx_dev
                                                .send(CaptureDeviceMessage::EndOfStream)
                                                .unwrap_or(());
                                            break;
                                        }
                                        Err(msg) => {
                                            status_channel_inner
                                                .send(StatusMessage::CaptureError(
                                                    msg.to_string(),
                                                ))
                                                .unwrap_or(());
                                            tx_dev
                                                .send(CaptureDeviceMessage::EndOfStream)
                                                .unwrap_or(());
                                            break;
                                        }
                                    }

                                    sync_linked_controls(
                                        &processing_params_inner,
                                        &mut cap_params,
                                        &mut capture_elements,
                                        &ctl,
                                    );
                                    chunk_nbr += 1;
                                }

                                if let Some(h) = thread_handle {
                                    match demote_current_thread_from_real_time(h) {
                                        Ok(_) => {
                                            debug!(
                                                "Capture inner thread returned to normal priority."
                                            )
                                        }
                                        Err(_) => {
                                            warn!(
                                                "Could not bring the inner capture thread back to normal priority."
                                            )
                                        }
                                    };
                                }
                            }
                            Err(err) => {
                                tx_state_dev
                                    .send(AlsaThreadState::Error(err.to_string()))
                                    .unwrap_or(());
                            }
                        }
                    }) {
                    Ok(handle) => handle,
                    Err(err) => {
                        status_channel
                            .send(StatusMessage::CaptureError(err.to_string()))
                            .unwrap_or(());
                        barrier.wait();
                        return;
                    }
                };

                match rx_state_dev.recv() {
                    Ok(AlsaThreadState::Ready(binary_format, pitch_speed)) => {
                        let pitch_supported = pitch_speed.is_some();
                        let bytes_per_sample = binary_format.bytes_per_sample();
                        let blockalign = bytes_per_sample * channels;

                        let mut capture_frames = chunksize;
                        let mut averager = countertimer::TimeAverage::new();
                        let mut watcher_averager = countertimer::TimeAverage::new();
                        let mut valuewatcher = countertimer::ValueWatcher::new(
                            capture_samplerate as f32,
                            RATE_CHANGE_THRESHOLD_VALUE,
                            RATE_CHANGE_THRESHOLD_COUNT,
                        );
                        let mut value_range = 0.0;
                        let mut chunk_stats = ChunkStats {
                            rms: vec![0.0; channels],
                            peak: vec![0.0; channels],
                        };
                        let mut rms_values = Vec::new();
                        let mut peak_values = Vec::new();
                        let used_channels = capture_status.read().used_channels.clone();
                        let mut channel_mask = Vec::with_capacity(channels);
                        let mut rate_adjust = 0.0;
                        // Sample rate measured over the last completed `rate_measure_interval`
                        // window, kept separate from the short update cadence.
                        let mut measured_rate = 0.0;
                        // The ring buffer fill after the last chunk was taken, so the rate
                        // watcher can count what arrived rather than what was taken.
                        let mut prev_ring_bytes = 0;
                        let mut silence_counter = countertimer::SilenceCounter::new(
                            silence_threshold,
                            silence_timeout,
                            capture_samplerate,
                            chunksize,
                        );
                        let mut state = ProcessingState::Running;
                        let mut saved_state = state;
                        let mut device_stalled = false;
                        let mut data_buffer = vec![0u8; 4 * blockalign * capture_frames];
                        let mut expected_chunk_nbr = 0usize;
                        let mut exit_forwarded = false;
                        let mut timeline = countertimer::FrameTimeline::new(capture_samplerate);
                        let mut popped_frames = 0u64;

                        status_channel.send(StatusMessage::CaptureReady).unwrap_or(());
                        barrier.wait();
                        tx_start_inner.send(()).unwrap_or(());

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

                        'outer: loop {
                            // The pitch control lives on the inner thread, so a speed for it
                            // is forwarded there. Exit goes there too: the inner thread ends
                            // the stream, and this loop follows when it reports the end.
                            // Once it has been forwarded, the channel is not polled again.
                            if !exit_forwarded {
                                match handle_capture_command(
                                    command_channel.try_recv(),
                                    &mut rate_adjust,
                                    &mut resampler,
                                    async_src,
                                    pitch_supported,
                                ) {
                                    CommandOutcome::Continue => {}
                                    CommandOutcome::SetPitch(speed) => {
                                        tx_inner_command
                                            .try_send(CaptureDeviceCommand::SetPitch(speed))
                                            .unwrap_or_default();
                                    }
                                    CommandOutcome::Exit | CommandOutcome::Disconnected => {
                                        tx_inner_command
                                            .send(CaptureDeviceCommand::Exit)
                                            .unwrap_or(());
                                        exit_forwarded = true;
                                    }
                                }
                            }

                            capture_frames = nbr_capture_frames(&resampler, capture_frames);
                            let capture_bytes = blockalign * capture_frames;
                            if data_buffer.len() < capture_bytes {
                                data_buffer.resize(capture_bytes, 0);
                            }

                            while device_consumer.occupied_len() < capture_bytes {
                                match rx_dev.recv() {
                                    Ok(CaptureDeviceMessage::Data {
                                        chunk_nbr,
                                        nbr_bytes,
                                        captured,
                                    }) => {
                                        if let Some((frames, time)) = captured {
                                            timeline.anchor(frames, time);
                                        }
                                        if chunk_nbr > expected_chunk_nbr {
                                            warn!(
                                                "Capture, samples were dropped, missing {} buffers.",
                                                chunk_nbr - expected_chunk_nbr
                                            );
                                        }
                                        expected_chunk_nbr = chunk_nbr + 1;
                                        if nbr_bytes == 0 {
                                            if !device_stalled {
                                                saved_state = state;
                                            }
                                            device_stalled = true;
                                            break;
                                        }
                                        if device_stalled {
                                            device_stalled = false;
                                            state = saved_state;
                                        }
                                    }
                                    Ok(CaptureDeviceMessage::EndOfStream) => {
                                        channel.send(AudioMessage::EndOfStream).unwrap_or(());
                                        break 'outer;
                                    }
                                    Err(err) => {
                                        channel.send(AudioMessage::EndOfStream).unwrap_or(());
                                        status_channel
                                            .send(StatusMessage::CaptureError(err.to_string()))
                                            .unwrap_or(());
                                        break 'outer;
                                    }
                                }
                            }

                            // Drain any remaining messages in the rx_dev channel
                            while let Ok(CaptureDeviceMessage::Data {
                                chunk_nbr,
                                nbr_bytes: _,
                                captured,
                            }) = rx_dev.try_recv()
                            {
                                if let Some((frames, time)) = captured {
                                    timeline.anchor(frames, time);
                                }
                                expected_chunk_nbr = chunk_nbr + 1;
                            }

                            if device_stalled {
                                if state != ProcessingState::Stalled {
                                    state = ProcessingState::Stalled;
                                    // The periodic status update below is skipped while stalled,
                                    // so publish the state change here.
                                    crate::set_capture_state(&capture_status, state);
                                    if channel.send(AudioMessage::Pause).is_err() {
                                        break;
                                    }
                                }
                                continue;
                            }

                            device_consumer.pop_slice(&mut data_buffer[0..capture_bytes]);
                            popped_frames += capture_frames as u64;
                            // What the device delivered since the last chunk, rather than the
                            // chunk itself. A chunk can only be taken once the period that
                            // completes it has arrived, so counting chunks times them up to a
                            // period late, and with a chunk size that is not a whole number of
                            // periods that put the measured rate up to a period per window off.
                            let ring_bytes = device_consumer.occupied_len();
                            let delivered_bytes = capture_bytes + ring_bytes - prev_ring_bytes;
                            prev_ring_bytes = ring_bytes;

                            averager.add_value(capture_bytes);
                            if let Some(capture_status_guard) = capture_status.try_upgradable_read()
                                && averager.larger_than_millis(capture_status_guard.update_interval as u64)
                            {
                                averager.restart();
                                if let Ok(mut capture_status) =
                                    RwLockUpgradableReadGuard::try_upgrade(capture_status_guard)
                                {
                                    capture_status.measured_samplerate = measured_rate as usize;
                                    capture_status.signal_range = value_range.to_f32();
                                    capture_status.rate_adjust = rate_adjust as f32;
                                    crate::update_capture_state(&mut capture_status, state);
                                }
                            }

                            watcher_averager.add_value(delivered_bytes);
                            let rate_measure_interval_ms = (1000.0 * rate_measure_interval) as u64;
                            if watcher_averager.larger_than_millis(rate_measure_interval_ms) {
                                let bytes_per_sec = watcher_averager.average();
                                watcher_averager.restart();
                                let measured_rate_f =
                                    bytes_per_sec / (channels * bytes_per_sample) as f64;
                                measured_rate = measured_rate_f;
                                let changed = valuewatcher.check_value(measured_rate_f as f32);
                                if changed && stop_on_rate_change {
                                    channel.send(AudioMessage::EndOfStream).unwrap_or(());
                                    status_channel
                                        .send(StatusMessage::CaptureFormatChange(
                                            measured_rate_f as usize,
                                        ))
                                        .unwrap_or(());
                                    break;
                                }
                            }

                            used_channels.copy_to(&mut channel_mask);
                            let mut chunk = buffer_to_chunk_rawbytes(
                                &data_buffer[0..capture_bytes],
                                channels,
                                &binary_format,
                                capture_bytes,
                                &channel_mask,
                                false,
                            );
                            if let Some(captured_at) = timeline.time_of(popped_frames) {
                                chunk.timestamp = captured_at;
                            }

                            chunk.update_stats(&mut chunk_stats);
                            crate::push_capture_audio_buffer(&capture_status, &chunk);
                            crate::update_capture_signal_status(
                                &capture_status,
                                &chunk_stats,
                                &mut rms_values,
                                &mut peak_values,
                            );

                            value_range = chunk.maxval - chunk.minval;
                            state = silence_counter.update(value_range);

                            if state == ProcessingState::Running {
                                if let Some(resampl) = &mut resampler {
                                    resampl.resample_chunk(&mut chunk, chunksize, channels);
                                }
                                if channel.send(AudioMessage::Audio(chunk)).is_err() {
                                    break;
                                }
                            } else if channel.send(AudioMessage::Pause).is_err() {
                                break;
                            }
                        }

                        if let Some(h) = thread_handle {
                            match demote_current_thread_from_real_time(h) {
                                Ok(_) => {
                                    debug!("Capture outer thread returned to normal priority.")
                                }
                                Err(_) => {
                                    warn!(
                                        "Could not bring the outer capture thread back to normal priority."
                                    )
                                }
                            };
                        }
                    }
                    Ok(AlsaThreadState::Error(err)) => {
                        status_channel
                            .send(StatusMessage::CaptureError(err))
                            .unwrap_or(());
                        barrier.wait();
                    }
                    Err(err) => {
                        status_channel
                            .send(StatusMessage::CaptureError(err.to_string()))
                            .unwrap_or(());
                        barrier.wait();
                    }
                }
                // The outer loop can end without telling the inner thread, for example
                // on a rate change. Hanging up both channels to it is what makes it exit:
                // it sees the command channel disconnect, and its blocking EndOfStream
                // send fails at once instead of waiting on a full channel nobody reads.
                drop(tx_inner_command);
                drop(rx_dev);
                innerhandle.join().unwrap_or(());
            })?;
        Ok(Box::new(handle))
    }
}
