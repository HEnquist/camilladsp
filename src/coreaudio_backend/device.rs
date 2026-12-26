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
use crate::config;
use crate::config::{BinarySampleFormat, ConfigError, CoreAudioSampleFormat};
use crate::utils::capture_command::{CommandOutcome, handle_capture_command, send_capture_done};
use crate::utils::conversions::{buffer_to_chunk_rawbytes, chunk_to_buffer_rawbytes};
use crate::utils::countertimer;
use crate::utils::rate_controller::RateAdjustReporter;
use crate::utils::resampling::{ChunkResampler, new_resampler, resampler_is_async};
use crate::utils::ringbuffer::{
    BacklogTrimmer, PlaybackDrain, RingBufferFeeder, append_from_ringbuffer, on_playback_restart,
    priming_frames,
};
use crossbeam_channel::{TryRecvError, TrySendError, bounded};
use dispatch::Semaphore;
use parking_lot::{Mutex, RwLock, RwLockUpgradableReadGuard};
use ringbuf::{HeapRb, traits::*};
use std::collections::VecDeque;
use std::mem;
use std::os::raw::c_void;
use std::ptr::{NonNull, null, null_mut};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::Duration;

use coreaudio::audio_unit::audio_format::LinearPcmFlags;
use coreaudio::audio_unit::macos_helpers::{
    AliveListener, RateListener, audio_unit_from_device_id, find_matching_physical_format,
    get_audio_device_ids, get_audio_device_supports_scope, get_default_device_id, get_device_name,
    get_hogging_pid, get_supported_physical_stream_formats, set_device_physical_stream_format,
    set_device_sample_rate, toggle_hog_mode,
};
use coreaudio::audio_unit::render_callback::{self, data};
use coreaudio::audio_unit::{AudioUnit, Element, Scope, StreamFormat};
use coreaudio::error::AudioCodecError;
use coreaudio::error::Error as CoreAudioError;

use libc::pid_t;
use objc2_audio_toolbox::{kAudioCodecUnknownPropertyError, kAudioUnitProperty_StreamFormat};
use objc2_core_audio::{
    AudioDeviceID, AudioObjectGetPropertyData, AudioObjectGetPropertyDataSize,
    AudioObjectPropertyAddress, AudioObjectPropertyScope, AudioObjectPropertySelector,
    AudioObjectSetPropertyData, kAudioDevicePropertyBufferFrameSize,
    kAudioDevicePropertyBufferFrameSizeRange, kAudioDevicePropertyClockSource,
    kAudioDevicePropertyClockSourceNameForIDCFString, kAudioDevicePropertyClockSources,
    kAudioDevicePropertyIOThreadOSWorkgroup, kAudioDevicePropertyLatency,
    kAudioDevicePropertySafetyOffset, kAudioDevicePropertyStereoPan,
    kAudioDevicePropertyStreamConfiguration, kAudioHardwareNoError,
    kAudioObjectPropertyElementMain, kAudioObjectPropertyElementWildcard,
    kAudioObjectPropertyScopeGlobal, kAudioObjectPropertyScopeInput,
    kAudioObjectPropertyScopeOutput,
};
use objc2_core_audio_types::{
    AudioBuffer, AudioStreamBasicDescription, AudioValueRange, AudioValueTranslation,
    kAudioFormatFlagIsFloat,
};
use objc2_core_foundation::CFString;

use crate::utils::audio_workgroup;
use crate::utils::rt_priority::{
    demote_current_thread_from_real_time, promote_current_thread_to_real_time,
};

use crate::CommandMessage;
use crate::ProcessingParameters;
use crate::ProcessingState;
use crate::Res;
use crate::StatusMessage;
use crate::{CaptureStatus, PlaybackStatus};

fn take_ownership(device_id: AudioDeviceID) -> Res<pid_t> {
    let mut device_pid =
        get_hogging_pid(device_id).map_err(|e| ConfigError::new(&format!("{e}")))?;
    let camilla_pid = std::process::id() as pid_t;
    if device_pid == camilla_pid {
        debug!("We already have exclusive access.");
    } else if device_pid != -1 {
        warn!("Device is owned by another process with pid {device_pid}!");
    } else {
        debug!("Device is free, trying to get exclusive access.");
        device_pid = toggle_hog_mode(device_id).map_err(|e| ConfigError::new(&format!("{e}")))?;
        if device_pid == camilla_pid {
            debug!("We have exclusive access.");
        } else {
            warn!(
                "Could not get exclusive access. CamillaDSP pid: {camilla_pid}, device owner pid: {device_pid}."
            );
        }
    }
    Ok(device_pid)
}

fn release_ownership(device_id: AudioDeviceID) -> Res<()> {
    trace!("Releasing any device ownership for device id {device_id}.");
    let device_owner_pid = match get_hogging_pid(device_id) {
        Ok(pid) => pid,
        Err(CoreAudioError::AudioCodec(AudioCodecError::UnknownProperty)) => return Ok(()),
        Err(err) => return Err(ConfigError::new(&format!("{err}")).into()),
    };

    let camilla_pid = std::process::id() as pid_t;
    if device_owner_pid == camilla_pid {
        debug!("Releasing exclusive access.");
        let new_device_pid =
            toggle_hog_mode(device_id).map_err(|e| ConfigError::new(&format!("{e}")))?;
        if new_device_pid == -1 {
            debug!("Exclusive access released.");
        } else {
            warn!(
                "Could not release exclusive access. CamillaDSP pid: {camilla_pid}, device owner pid: {new_device_pid}."
            );
        }
    }
    Ok(())
}

/// Find the device id for a device name and scope (input or output).
/// Some devices are listed as two device ids with the same name,
/// where one supports playback and the other capture.
pub fn get_device_id_from_name_and_scope(name: &str, input: bool) -> Option<AudioDeviceID> {
    let scope = match input {
        false => Scope::Output,
        true => Scope::Input,
    };
    if let Ok(all_ids) = get_audio_device_ids() {
        return all_ids
            .iter()
            .find(|id| {
                get_device_name(**id).unwrap_or_default() == name
                    && get_audio_device_supports_scope(**id, scope).unwrap_or_default()
            })
            .copied();
    }
    None
}

#[derive(Clone, Debug)]
pub struct CoreaudioPlaybackDevice {
    pub devname: Option<String>,
    pub samplerate: usize,
    pub chunksize: usize,
    pub channels: usize,
    pub sample_format: Option<CoreAudioSampleFormat>,
    pub exclusive: bool,
    pub target_level: usize,
    pub adjust_period: f32,
    pub enable_rate_adjust: bool,
    /// Drop the backlog that arrives after a restart, see `BacklogTrimmer`.
    pub trim_backlog: bool,
}

#[derive(Clone, Debug)]
pub struct CoreaudioCaptureDevice {
    pub devname: Option<String>,
    pub samplerate: usize,
    pub resampler_config: Option<config::Resampler>,
    pub capture_samplerate: usize,
    pub chunksize: usize,
    pub channels: usize,
    pub sample_format: Option<CoreAudioSampleFormat>,
    pub silence_threshold: f64,
    pub silence_timeout: f64,
    pub stop_on_rate_change: bool,
    pub rate_measure_interval: f32,
    pub enable_rate_adjust: bool,
}

pub fn list_device_names(input: bool) -> Vec<String> {
    let mut names = Vec::new();
    if let Ok(all_ids) = get_audio_device_ids() {
        for device_id in all_ids.iter() {
            if let Ok(name) = get_device_name(*device_id)
                && device_supports_scope(*device_id, input)
            {
                names.push(name.to_string());
            }
        }
    }
    names
}

pub fn list_available_devices(input: bool) -> Vec<(String, String)> {
    let names = list_device_names(input);
    names.iter().map(|n| (n.clone(), n.clone())).collect()
}

fn get_physical_capabilities(device_id: AudioDeviceID, capabilities_map: &mut CapabilitiesMap) {
    if let Ok(supported_formats) = get_supported_physical_stream_formats(device_id) {
        for ranged_desc in supported_formats {
            let asbd = ranged_desc.mFormat;
            let channels = asbd.mChannelsPerFrame as usize;

            let format_str = match get_format_from_asbd(&asbd) {
                Some(fmt) => coreaudio_format_to_str(fmt).to_string(),
                None => continue,
            };

            let rates =
                if ranged_desc.mSampleRateRange.mMinimum == ranged_desc.mSampleRateRange.mMaximum {
                    vec![ranged_desc.mSampleRateRange.mMinimum as usize]
                } else {
                    // Expand continuous ranges against the shared standard rate
                    // table so clients see all usable discrete rates, not just
                    // the endpoints.
                    let min = ranged_desc.mSampleRateRange.mMinimum as usize;
                    let max = ranged_desc.mSampleRateRange.mMaximum as usize;
                    crate::STANDARD_RATES
                        .iter()
                        .filter(|&&r| (r as usize) >= min && (r as usize) <= max)
                        .map(|&r| r as usize)
                        .collect()
                };

            let rate_map = capabilities_map.entry(channels).or_default();
            for rate in rates {
                rate_map.entry(rate).or_default().push(format_str.clone());
            }
        }
    }
}

pub fn get_device_capabilities(
    device_name: &str,
    input: bool,
) -> Result<crate::AudioDeviceDescriptor, crate::DeviceError> {
    let device_id = match get_device_id_from_name_and_scope(device_name, input) {
        Some(id) => id,
        None => return Err(crate::DeviceError::DeviceNotFound(device_name.to_string())),
    };

    if !device_supports_scope(device_id, input) {
        return Err(crate::DeviceError::DeviceNotFound(device_name.to_string()));
    }

    let mut capabilities_map: CapabilitiesMap = std::collections::HashMap::new();

    get_physical_capabilities(device_id, &mut capabilities_map);

    Ok(crate::AudioDeviceDescriptor {
        name: device_name.to_string(),
        description: device_name.to_string(),
        capability_sets: vec![crate::DeviceCapabilitySet {
            mode: crate::CapabilityMode::Unified,
            capabilities: capabilities_from_map(capabilities_map),
        }],
    })
}

fn coreaudio_format_to_str(fmt: CoreAudioSampleFormat) -> &'static str {
    match fmt {
        CoreAudioSampleFormat::S16 => "S16",
        CoreAudioSampleFormat::S24 => "S24",
        CoreAudioSampleFormat::S32 => "S32",
        CoreAudioSampleFormat::F32 => "F32",
    }
}

fn get_format_from_asbd(asbd: &AudioStreamBasicDescription) -> Option<CoreAudioSampleFormat> {
    let is_float = (asbd.mFormatFlags & kAudioFormatFlagIsFloat) != 0;
    let bit_depth = asbd.mBitsPerChannel;
    if is_float {
        if bit_depth == 32 {
            Some(CoreAudioSampleFormat::F32)
        } else {
            None
        }
    } else {
        match bit_depth {
            16 => Some(CoreAudioSampleFormat::S16),
            24 => Some(CoreAudioSampleFormat::S24),
            32 => Some(CoreAudioSampleFormat::S32),
            _ => None,
        }
    }
}

fn device_supports_scope(device_id: u32, input: bool) -> bool {
    let scope = if input {
        kAudioObjectPropertyScopeInput
    } else {
        kAudioObjectPropertyScopeOutput
    };
    let property_address = AudioObjectPropertyAddress {
        mSelector: kAudioDevicePropertyStreamConfiguration,
        mScope: scope,
        mElement: kAudioObjectPropertyElementWildcard,
    };

    let data_size = 0u32;
    let status = unsafe {
        AudioObjectGetPropertyDataSize(
            device_id,
            NonNull::from(&property_address),
            0,
            null(),
            NonNull::from(&data_size),
        )
    };
    if status != kAudioHardwareNoError {
        return false;
    }
    // This gives the length of the buffer list, there is no need to read the actual list.
    let nbr_buffers =
        (data_size - mem::size_of::<u32>() as u32) / mem::size_of::<AudioBuffer>() as u32;
    nbr_buffers > 0
}

type CapabilitiesMap =
    std::collections::HashMap<usize, std::collections::HashMap<usize, Vec<String>>>;

/// Convert a capabilities map into a sorted Vec<ChannelCapability>.
fn capabilities_from_map(map: CapabilitiesMap) -> Vec<crate::ChannelCapability> {
    let mut capabilities: Vec<crate::ChannelCapability> = map
        .into_iter()
        .map(|(channels, rate_map)| {
            let mut samplerates: Vec<crate::SamplerateCapability> = rate_map
                .into_iter()
                .map(|(samplerate, mut formats)| {
                    formats.sort_unstable();
                    formats.dedup();
                    crate::SamplerateCapability {
                        samplerate,
                        formats,
                    }
                })
                .collect();
            samplerates.sort_unstable_by_key(|s| s.samplerate);
            crate::ChannelCapability {
                channels,
                samplerates,
            }
        })
        .collect();
    capabilities.sort_unstable_by_key(|c| c.channels);
    capabilities
}

fn open_coreaudio_playback(
    devname: &Option<String>,
    samplerate: usize,
    channels: usize,
    sample_format: &Option<CoreAudioSampleFormat>,
    exclusive: bool,
) -> Res<(AudioUnit, AudioDeviceID)> {
    let device_id = if let Some(name) = devname {
        trace!(
            "Available playback devices: {:?}.",
            list_device_names(false)
        );
        match get_device_id_from_name_and_scope(name, false) {
            Some(dev) => dev,
            None => {
                let msg = format!("Could not find playback device '{name}'");
                return Err(ConfigError::new(&msg).into());
            }
        }
    } else {
        match get_default_device_id(false) {
            Some(dev) => dev,
            None => {
                let msg = "Could not get default playback device".to_string();
                return Err(ConfigError::new(&msg).into());
            }
        }
    };
    trace!("Playback device id: {device_id}.");

    let mut audio_unit = audio_unit_from_device_id(device_id, false)
        .map_err(|e| ConfigError::new(&format!("{e}")))?;

    trace!("Created playback audio unit.");
    if exclusive {
        take_ownership(device_id)?;
    } else {
        release_ownership(device_id)?;
    }

    if let Some(sfmt) = sample_format {
        let phys_format = match *sfmt {
            CoreAudioSampleFormat::S16 => coreaudio::audio_unit::SampleFormat::I16,
            CoreAudioSampleFormat::S24 => coreaudio::audio_unit::SampleFormat::I24,
            CoreAudioSampleFormat::S32 => coreaudio::audio_unit::SampleFormat::I32,
            CoreAudioSampleFormat::F32 => coreaudio::audio_unit::SampleFormat::F32,
        };

        let physical_stream_format = StreamFormat {
            sample_rate: samplerate as f64,
            sample_format: phys_format,
            flags: LinearPcmFlags::empty(),
            channels: channels as u32,
        };

        trace!(
            "Available formats: {:?}.",
            get_supported_physical_stream_formats(device_id)
        );
        if let Some(phys_asbd) = find_matching_physical_format(device_id, physical_stream_format) {
            debug!("Set phys playback stream format.");
            set_device_physical_stream_format(device_id, phys_asbd).map_err(|_| {
                ConfigError::new("Failed to find matching physical playback format.")
            })?;
        } else {
            let msg = "Failed to find matching physical playback format.";
            return Err(ConfigError::new(msg).into());
        }
    } else {
        trace!("Set playback device sample rate.");
        set_device_sample_rate(device_id, samplerate as f64)
            .map_err(|e| ConfigError::new(&format!("{e}")))?;
    }

    let stream_format = StreamFormat {
        sample_rate: samplerate as f64,
        sample_format: coreaudio::audio_unit::SampleFormat::F32,
        flags: LinearPcmFlags::IS_FLOAT | LinearPcmFlags::IS_PACKED,
        channels: channels as u32,
    };

    let id = kAudioUnitProperty_StreamFormat;
    let asbd = stream_format.to_asbd();
    audio_unit
        .set_property(id, Scope::Input, Element::Output, Some(&asbd))
        .map_err(|e| ConfigError::new(&format!("{e}")))?;

    debug!("Opened CoreAudio playback device {devname:?}.");
    Ok((audio_unit, device_id))
}

fn open_coreaudio_capture(
    devname: &Option<String>,
    samplerate: usize,
    channels: usize,
    sample_format: &Option<CoreAudioSampleFormat>,
) -> Res<(AudioUnit, AudioDeviceID)> {
    let device_id = if let Some(name) = devname {
        debug!("Available capture devices: {:?}.", list_device_names(true));
        match get_device_id_from_name_and_scope(name, true) {
            Some(dev) => dev,
            None => {
                let msg = format!("Could not find capture device '{name}'.");
                return Err(ConfigError::new(&msg).into());
            }
        }
    } else {
        match get_default_device_id(true) {
            Some(dev) => dev,
            None => {
                let msg = "Could not get default capture device.".to_string();
                return Err(ConfigError::new(&msg).into());
            }
        }
    };

    let mut audio_unit = audio_unit_from_device_id(device_id, true)
        .map_err(|e| ConfigError::new(&format!("{e}")))?;

    if let Some(sfmt) = sample_format {
        let phys_format = match *sfmt {
            CoreAudioSampleFormat::S16 => coreaudio::audio_unit::SampleFormat::I16,
            CoreAudioSampleFormat::S24 => coreaudio::audio_unit::SampleFormat::I24,
            CoreAudioSampleFormat::S32 => coreaudio::audio_unit::SampleFormat::I32,
            CoreAudioSampleFormat::F32 => coreaudio::audio_unit::SampleFormat::F32,
        };

        let physical_stream_format = StreamFormat {
            sample_rate: samplerate as f64,
            sample_format: phys_format,
            flags: LinearPcmFlags::empty(),
            channels: channels as u32,
        };

        trace!(
            "Available formats: {:?}.",
            get_supported_physical_stream_formats(device_id)
        );
        if let Some(phys_asbd) = find_matching_physical_format(device_id, physical_stream_format) {
            debug!("Set phys capture stream format.");
            set_device_physical_stream_format(device_id, phys_asbd).map_err(|_| {
                ConfigError::new("Failed to find matching physical capture format.")
            })?;
        } else {
            let msg = "Failed to find matching physical capture format.";
            return Err(ConfigError::new(msg).into());
        }
    } else {
        set_device_sample_rate(device_id, samplerate as f64)
            .map_err(|e| ConfigError::new(&format!("{e}")))?;
    }

    debug!("Set capture stream format.");
    let stream_format = StreamFormat {
        sample_rate: samplerate as f64,
        sample_format: coreaudio::audio_unit::SampleFormat::F32,
        flags: LinearPcmFlags::IS_FLOAT | LinearPcmFlags::IS_PACKED,
        channels: channels as u32,
    };

    let id = kAudioUnitProperty_StreamFormat;
    let asbd = stream_format.to_asbd();
    audio_unit
        .set_property(id, Scope::Output, Element::Input, Some(&asbd))
        .map_err(|e| ConfigError::new(&format!("{e}")))?;

    debug!("Opened CoreAudio capture device {devname:?}.");
    Ok((audio_unit, device_id))
}

/// Read a fixed size property in the global scope of a device.
/// `value` only provides the initial contents of the buffer the property is read into.
fn get_global_property<T>(
    device_id: AudioDeviceID,
    selector: AudioObjectPropertySelector,
    value: T,
) -> Result<T, i32> {
    get_property(device_id, selector, kAudioObjectPropertyScopeGlobal, value)
}

fn get_property<T>(
    device_id: AudioDeviceID,
    selector: AudioObjectPropertySelector,
    scope: AudioObjectPropertyScope,
    mut value: T,
) -> Result<T, i32> {
    let property_address = AudioObjectPropertyAddress {
        mSelector: selector,
        mScope: scope,
        mElement: kAudioObjectPropertyElementMain,
    };
    let data_size = mem::size_of::<T>() as u32;
    let status = unsafe {
        AudioObjectGetPropertyData(
            device_id,
            NonNull::from(&property_address),
            0,
            null(),
            NonNull::from(&data_size),
            NonNull::from(&mut value).cast(),
        )
    };
    if status == 0 { Ok(value) } else { Err(status) }
}

/// The audio workgroup of the IO thread of a device.
/// The property only exists from macOS 11, older versions return `None`.
fn get_io_workgroup(device_id: AudioDeviceID) -> Option<audio_workgroup::Workgroup> {
    match get_global_property(
        device_id,
        kAudioDevicePropertyIOThreadOSWorkgroup,
        null_mut::<c_void>(),
    ) {
        // The caller is responsible for releasing the returned workgroup.
        Ok(workgroup) => unsafe { audio_workgroup::Workgroup::from_retained(workgroup) },
        Err(status) => {
            debug!("The device has no audio workgroup, error code: {status}.");
            None
        }
    }
}

/// Ask the device for IO buffers of `frames` frames, clamped to the range it supports, and return
/// the buffer size it uses afterwards.
///
/// Only a smaller size than the current one is ever requested. A larger one would only add latency
/// compared to leaving the device alone, since chunks larger than the device buffer work fine.
fn request_buffer_frame_size(device_id: AudioDeviceID, frames: usize) -> Option<usize> {
    let current = match get_global_property(device_id, kAudioDevicePropertyBufferFrameSize, 0u32) {
        Ok(size) => size,
        Err(status) => {
            warn!("Unable to read the device buffer size, error code: {status}.");
            return None;
        }
    };
    let range = match get_global_property(
        device_id,
        kAudioDevicePropertyBufferFrameSizeRange,
        AudioValueRange {
            mMinimum: 0.0,
            mMaximum: 0.0,
        },
    ) {
        Ok(range) => range,
        Err(status) => {
            warn!("Unable to read the device buffer size range, error code: {status}.");
            return Some(current as usize);
        }
    };
    let wanted = (frames as f64).min(range.mMaximum).max(range.mMinimum) as u32;
    debug!(
        "Device buffer size is {current} frames, supported range {} to {}.",
        range.mMinimum, range.mMaximum
    );
    if wanted >= current {
        return Some(current as usize);
    }
    debug!("Requesting a device buffer size of {wanted} frames.");
    let property_address = AudioObjectPropertyAddress {
        mSelector: kAudioDevicePropertyBufferFrameSize,
        mScope: kAudioObjectPropertyScopeGlobal,
        mElement: kAudioObjectPropertyElementMain,
    };
    let status = unsafe {
        AudioObjectSetPropertyData(
            device_id,
            NonNull::from(&property_address),
            0,
            null(),
            mem::size_of::<u32>() as u32,
            NonNull::from(&wanted).cast(),
        )
    };
    if status != 0 {
        warn!("Unable to set the device buffer size, error code: {status}.");
    }
    match get_global_property(device_id, kAudioDevicePropertyBufferFrameSize, 0u32) {
        Ok(size) => Some(size as usize),
        Err(status) => {
            warn!("Unable to read the device buffer size, error code: {status}.");
            Some(current as usize)
        }
    }
}

/// How many frames the device holds between the IO buffer and the output, the latency plus
/// the safety offset. Zero for a property that can't be read.
fn output_latency_frames(device_id: AudioDeviceID) -> usize {
    [
        kAudioDevicePropertyLatency,
        kAudioDevicePropertySafetyOffset,
    ]
    .into_iter()
    .map(|selector| {
        get_property(device_id, selector, kAudioObjectPropertyScopeOutput, 0u32).unwrap_or(0)
            as usize
    })
    .sum()
}

/// Log the buffer size a device ended up with. When it is larger than the chunk, suggest the
/// chunk size that matches it. `matching_chunksize` is the buffer size converted to the processing
/// sample rate.
fn log_buffer_frame_size(
    direction: &str,
    buffer_frames: usize,
    requested_frames: usize,
    matching_chunksize: usize,
) {
    info!("The {direction} device uses buffers of {buffer_frames} frames.");
    if buffer_frames > requested_frames {
        info!(
            "The {direction} device does not support buffers as small as the chunk size. \
            Set chunksize to {matching_chunksize} to match the device buffer."
        );
    }
}

/// The number of frames per callback assumed when the device buffer size can't be read.
const FALLBACK_CALLBACK_FRAMES: usize = 512;

enum PlaybackDeviceMessage {
    Data(usize),
}

/// Start a playback thread listening for AudioMessages via a channel.
impl PlaybackDevice for CoreaudioPlaybackDevice {
    fn start(
        &mut self,
        channel: AudioReceiver,
        barrier: Arc<Barrier>,
        status_channel: crossbeam_channel::Sender<StatusMessage>,
        playback_status: Arc<RwLock<PlaybackStatus>>,
        processing_params: Arc<ProcessingParameters>,
    ) -> Res<Box<thread::JoinHandle<()>>> {
        let devname = self.devname.clone();
        let samplerate = self.samplerate;
        let chunksize = self.chunksize;
        let channels = self.channels;
        let sample_format = self.sample_format;
        let exclusive = self.exclusive;
        let target_level = if self.target_level > 0 {
            self.target_level
        } else {
            self.chunksize
        };
        let adjust_period = self.adjust_period;
        let adjust = self.adjust_period > 0.0 && self.enable_rate_adjust;
        let trim_backlog = self.trim_backlog;
        let handle = thread::Builder::new()
            .name("CoreaudioPlayback".to_string())
            .spawn(move || {
                let (mut audio_unit, device_id) = match open_coreaudio_playback(
                    &devname,
                    samplerate,
                    channels,
                    &sample_format,
                    exclusive,
                ) {
                    Ok(audio_unit) => audio_unit,
                    Err(err) => {
                        status_channel
                            .send(StatusMessage::PlaybackError(err.to_string()))
                            .unwrap_or(());
                        barrier.wait();
                        return;
                    }
                };
                let callback_frames = match request_buffer_frame_size(device_id, chunksize) {
                    Some(frames) => {
                        log_buffer_frame_size("playback", frames, chunksize, frames);
                        frames
                    }
                    None => FALLBACK_CALLBACK_FRAMES,
                };
                // At the end of a stream, the callback that writes the last frames is followed
                // by one that runs while the device plays them, and one after that. Then the
                // device latency and safety offset have to pass as well.
                let drain_tail_callbacks =
                    2 + output_latency_frames(device_id).div_ceil(callback_frames);
                let drain_timeout = Duration::from_secs_f64(4.0 * callback_frames as f64 / samplerate as f64)
                    + Duration::from_millis(200);
                let drain = PlaybackDrain::new();
                let drain_cb = drain.clone();
                let drain_params = processing_params.clone();
                // Published until this thread exits.
                let _workgroup = get_io_workgroup(device_id)
                    .map(|workgroup| audio_workgroup::publish(workgroup, true));

                // The headroom for the callbacks was sized for 1024 frames before the buffer
                // size was known, and is kept at least that large.
                let headroom_frames = callback_frames.max(1024);
                let channel_capacity = 8 * headroom_frames / chunksize + 3;
                debug!("Using a playback channel capacity of {channel_capacity} chunks.");
                let (tx_dev, rx_dev) = bounded(channel_capacity);
                let buffer_fill = Arc::new(Mutex::new(countertimer::DeviceBufferEstimator::new(samplerate, chunksize)));
                let buffer_fill_clone = buffer_fill.clone();
                let mut chunk_stats = ChunkStats {
                    rms: vec![0.0; channels],
                    peak: vec![0.0; channels],
                };
                let mut rms_values = Vec::new();
                let mut peak_values = Vec::new();
                let clipped_counter = playback_status.read().clipped_samples.clone();
                let blockalign = 4 * channels;

                let mut rate_reporter = RateAdjustReporter::new(samplerate, adjust_period, target_level, adjust, processing_params);
                trace!("Build output stream.");
                let mut conversion_result;
                let mut sample_queue: VecDeque<u8> =
                    VecDeque::with_capacity((16 * chunksize  + target_level) * blockalign);

                let ringbuffer = HeapRb::<u8>::new(blockalign * ( 2 * chunksize + 2 * headroom_frames ));
                let (mut device_producer, mut device_consumer) = ringbuffer.split();

                type Args = render_callback::Args<data::InterleavedBytes<f32>>;

                let mut running = false;
                let mut starting = true;
                // Set by the callback every time playback starts or restarts.
                let playback_restarted = Arc::new(AtomicBool::new(false));
                let playback_restarted_cb = playback_restarted.clone();
                // Callbacks since the last frames of an ended stream were written.
                let mut drained_callbacks = 0;

                let callback_res = audio_unit.set_render_callback(move |args: Args| {
                    let Args {
                        num_frames, data, ..
                    } = args;
                    trace!("Playback cb called with {num_frames} frames.");
                    while sample_queue.len() < (blockalign * num_frames) {
                        trace!("playback loop needs more samples, reading from channel");
                        match rx_dev.try_recv() {
                            Ok(PlaybackDeviceMessage::Data(bytes)) => {
                                trace!("Received a chunk.");
                                if !running {
                                    running = true;
                                    if starting {
                                        starting = false;
                                    }
                                    else {
                                        info!("Restarting playback after buffer underrun.");
                                    }
                                    // The ring buffer also holds this chunk, which is not counted.
                                    let queued_frames = (sample_queue.len()
                                        + device_consumer.occupied_len())
                                    .saturating_sub(bytes)
                                        / blockalign;
                                    let silence = priming_frames(target_level, queued_frames);
                                    debug!("Inserting {silence} silent frames to reach target delay.");
                                    sample_queue.resize(sample_queue.len() + blockalign * silence, 0);
                                    // Data held up before the device may arrive on top of
                                    // the silence, let the playback thread drop it.
                                    playback_restarted_cb.store(true, Ordering::Release);
                                }
                                append_from_ringbuffer(&mut device_consumer, &mut sample_queue, bytes);
                            }
                            Err(_) => {
                                // After the end of the stream, running out is not an underrun.
                                if !drain_cb.is_draining() {
                                    if running {
                                        running = false;
                                        warn!("Playback interrupted, no data available.");
                                    }
                                    trace!(
                                        "CoreAudio playback callback: underrun, filled {} bytes of silence.",
                                        blockalign * num_frames - sample_queue.len()
                                    );
                                }
                                sample_queue.resize(blockalign * num_frames, 0);
                            }
                        }
                    }
                    let nbr_bytes = data.buffer.len();
                    data.buffer.copy_from_slice(&sample_queue.make_contiguous()[..nbr_bytes]);
                    sample_queue.drain(..nbr_bytes);
                    if drain_cb.is_draining() {
                        drain_cb.tick();
                        if sample_queue.is_empty() && rx_dev.is_empty() {
                            drained_callbacks += 1;
                            if drained_callbacks > drain_tail_callbacks {
                                drain_cb.finish();
                            }
                        }
                    }
                    let curr_buffer_fill =
                        sample_queue.len() / blockalign + rx_dev.len() * chunksize;
                    if let Some(mut estimator) = buffer_fill_clone.try_lock() {
                        estimator.add(curr_buffer_fill)
                    }
                    Ok(())
                });
                match callback_res {
                    Ok(()) => {}
                    Err(err) => {
                        status_channel
                            .send(StatusMessage::PlaybackError(err.to_string()))
                            .unwrap_or(());
                        release_ownership(device_id).unwrap_or(());
                        barrier.wait();
                        return;
                    }
                }

                let mut alive_listener = AliveListener::new(device_id);
                if let Err(err) = alive_listener.register() {
                    warn!("Unable to register playback device alive listener, error: {err}.");
                }

                let (rate_tx, rate_rx) = mpsc::channel();
                let mut rate_listener = RateListener::new(device_id, Some(rate_tx));
                if let Err(err) = rate_listener.register() {
                    warn!("Unable to register playback rate listener, error: {err}.");
                }

                match status_channel.send(StatusMessage::PlaybackReady) {
                    Ok(()) => {}
                    Err(_err) => {}
                }

                let mut buf = vec![
                                0u8;
                                channels
                                    * chunksize
                                    * BinarySampleFormat::F32_LE.bytes_per_sample()
                            ];

                debug!("Playback device ready and waiting.");
                barrier.wait();
                debug!("Playback device starts now!");
                match audio_unit.start() {
                    Ok(()) => {}
                    Err(err) => {
                        status_channel
                            .send(StatusMessage::PlaybackError(err.to_string()))
                            .unwrap_or(());
                        release_ownership(device_id).unwrap_or(());
                        return;
                    }
                }
                let thread_handle =
                match promote_current_thread_to_real_time(chunksize as u32, samplerate as u32) {
                    Ok(h) => {
                        debug!("Playback thread has real-time priority.");
                        Some(h)
                    }
                    Err(err) => {
                        warn!(
                            "Playback thread could not get real time priority, error: {err}."
                        );
                        None
                    }
                };
                audio_workgroup::join_current_thread("Playback");
                let mut feeder = RingBufferFeeder::new(chunksize, samplerate);
                let mut backlog_trimmer =
                    BacklogTrimmer::new(trim_backlog, target_level, chunksize, samplerate);
                'deviceloop: loop {
                    if !alive_listener.is_alive() {
                        error!("Playback device is no longer alive");
                        status_channel
                            .send(StatusMessage::PlaybackError(
                                "Playback device is no longer alive".to_string(),
                            ))
                            .unwrap_or(());
                        break 'deviceloop;
                    }
                    match rate_rx.try_recv() {
                        Ok(rate) => {
                            debug!("Playback rate change event, new rate: {rate}.");
                            if rate as usize != samplerate {
                                status_channel.send(StatusMessage::PlaybackFormatChange(rate as usize)).unwrap_or(());
                                break 'deviceloop;
                            }
                        },
                        Err(mpsc::TryRecvError::Empty) => {}
                        Err(mpsc::TryRecvError::Disconnected) => {
                            error!("Rate event queue closed!");
                            status_channel.send(StatusMessage::PlaybackError("Rate listener channel closed".to_string())).unwrap_or(());
                            break 'deviceloop;
                        }
                    }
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
                            crate::push_playback_audio_buffer(&playback_status, &chunk);
                            conversion_result = chunk_to_buffer_rawbytes(
                                chunk,
                                &mut buf,
                                &BinarySampleFormat::F32_LE,
                            );
                            crate::update_playback_signal_status(
                                &playback_status,
                                &chunk_stats,
                                &mut rms_values,
                                &mut peak_values,
                                conversion_result.1,
                                &clipped_counter,
                            );
                            let bytes_to_write = conversion_result.0;
                            if !feeder.push(&mut device_producer, &buf[0..bytes_to_write]) {
                                continue;
                            }
                            match tx_dev.send(PlaybackDeviceMessage::Data(bytes_to_write)) {
                                Ok(_) => {}
                                Err(err) => {
                                    error!("Playback device channel error: {err}.");
                                    status_channel
                                        .send(StatusMessage::PlaybackError(err.to_string()))
                                        .unwrap_or(());
                                    break;
                                }
                            }
                        }
                        Ok(AudioMessage::Pause) => {
                            trace!("Pause message received.");
                            rate_reporter.interrupt();
                        }
                        Ok(AudioMessage::EndOfStream) => {
                            // Stopping the device right away would cut off what it has queued.
                            drain.end_of_stream();
                            drain.wait(drain_timeout, &drain_params.playback_drain_cancelled);
                            status_channel
                                .send(StatusMessage::PlaybackDone)
                                .unwrap_or(());
                            break;
                        }
                        Err(err) => {
                            error!("Message channel error: {err}");
                            status_channel
                                .send(StatusMessage::PlaybackError(err.to_string()))
                                .unwrap_or(());
                            break;
                        }
                    }
                }
                audio_workgroup::leave_current_thread();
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
                release_ownership(device_id).unwrap_or(());
            })?;
        Ok(Box::new(handle))
    }
}

fn nbr_capture_frames(resampler: &Option<ChunkResampler>, capture_frames: usize) -> usize {
    if let Some(resampl) = &resampler {
        #[cfg(feature = "debug")]
        trace!(
            "Resampler needs {} frames.",
            resampl.resampler.input_frames_next()
        );
        resampl.resampler.input_frames_next()
    } else {
        capture_frames
    }
}

/// Start a capture thread providing AudioMessages via a channel
impl CaptureDevice for CoreaudioCaptureDevice {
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
        let sample_format = self.sample_format;
        let resampler_config = self.resampler_config;
        let async_src = resampler_is_async(&resampler_config);
        let silence_timeout = self.silence_timeout;
        let silence_threshold = self.silence_threshold;
        let stop_on_rate_change = self.stop_on_rate_change;
        let rate_measure_interval = (1000.0 * self.rate_measure_interval) as u64;
        let enable_rate_adjust = self.enable_rate_adjust;
        let blockalign = 4 * channels;

        let handle = thread::Builder::new()
            .name("CoreaudioCapture".to_string())
            .spawn(move || {
                let mut resampler = new_resampler(
                        &resampler_config,
                        channels,
                        samplerate,
                        capture_samplerate,
                        chunksize,
                    processing_params.clone(),
                    );
                trace!("Build input stream.");
                let (mut audio_unit, device_id) = match open_coreaudio_capture(&devname, capture_samplerate, channels, &sample_format) {
                    Ok(audio_unit) => audio_unit,
                    Err(err) => {
                        status_channel
                            .send(StatusMessage::CaptureError(err.to_string()))
                            .unwrap_or(());
                        barrier.wait();
                        return;
                    }
                };
                // The length of a chunk at the capture sample rate.
                let chunk_frames = (chunksize * capture_samplerate).div_ceil(samplerate);
                let callback_frames = match request_buffer_frame_size(device_id, chunk_frames) {
                    Some(frames) => {
                        let matching_chunksize = (frames * samplerate).div_ceil(capture_samplerate);
                        log_buffer_frame_size("capture", frames, chunk_frames, matching_chunksize);
                        frames
                    }
                    None => FALLBACK_CALLBACK_FRAMES,
                };
                // Published until this thread exits. Only used when playback publishes nothing.
                let _workgroup = get_io_workgroup(device_id)
                    .map(|workgroup| audio_workgroup::publish(workgroup, false));

                let channel_capacity = if let Some(resamp) = &resampler {
                    let max_input_frames = resamp.resampler.input_frames_max();
                    32*(chunksize + max_input_frames)/callback_frames + 10
                } else {
                    32*chunksize/callback_frames + 10
                };

                debug!("Using a capture channel capacity of {channel_capacity} buffers.");
                let (tx_dev, rx_dev) = bounded(channel_capacity);

                // Semaphore used to wake up the waiting capture thread from the callback.
                let semaphore = Semaphore::new(0);
                let device_sph = semaphore.clone();

                let buffer_capacity_frames = if let Some(resamp) = &resampler {
                    resamp.resampler.input_frames_max()
                } else {
                    chunksize
                };
                // The headroom for the callbacks was sized for 512 frames before the buffer
                // size was known, and is kept at least that large.
                let headroom_frames = callback_frames.max(512);
                let ringbuffer = HeapRb::<u8>::new(blockalign * ( 2 * buffer_capacity_frames + 2 * headroom_frames ));
                let (mut device_producer, mut device_consumer) = ringbuffer.split();

                let mut chunk_counter = 0;
                let mut ring_full = false;

                type Args = render_callback::Args<data::InterleavedBytes<f32>>;

                let callback_res = audio_unit.set_input_callback(move |args: Args| {
                    let Args {
                        num_frames, data, ..
                    } = args;
                    trace!("Capture call, read {num_frames} frames.");

                    let pushed_bytes = device_producer.push_slice(data.buffer);
                    if pushed_bytes < data.buffer.len() {
                        if !ring_full {
                            warn!("Capture ring buffer is full, dropping samples");
                            ring_full = true;
                        }
                        trace!(
                            "Capture ring buffer is full, dropped {} out of {} bytes",
                            data.buffer.len() - pushed_bytes,
                            data.buffer.len()
                        );
                    } else {
                        ring_full = false;
                    }
                    match tx_dev.try_send((chunk_counter, pushed_bytes)) {
                        Ok(()) => {
                            device_sph.signal();
                        },
                        Err(TrySendError::Full((nbr, length_bytes))) => {
                            trace!("Capture notification channel full, dropped notification for chunk {nbr} with {length_bytes} bytes");
                        }
                        Err(_) => {
                            error!("Error sending, channel disconnected");
                        }
                    }
                    chunk_counter += 1;
                    Ok(())
                });

                match callback_res {
                    Ok(()) => {},
                    Err(err) => {
                        channel.send(AudioMessage::EndOfStream).unwrap_or(());
                        status_channel.send(StatusMessage::CaptureError(err.to_string() )).unwrap_or(());
                        barrier.wait();
                        return;
                    },
                }
                let (rate_tx, rate_rx) = mpsc::channel();
                let mut rate_listener = RateListener::new(device_id, Some(rate_tx));
                if let Err(err) = rate_listener.register() {
                    warn!("Unable to register capture rate listener, error: {err}.");
                }
                let mut alive_listener = AliveListener::new(device_id);
                if let Err(err) = alive_listener.register() {
                    warn!("Unable to register capture device alive listener, error: {err}.");
                }

                let mut capture_frames = chunksize;
                capture_frames = nbr_capture_frames(
                    &resampler,
                    capture_frames,
                );

                // The clock source and pitch belong to the device and outlive this process,
                // and other programs may use them too, so they are only touched when rate
                // adjust is going to write them.
                let pitch_supported = enable_rate_adjust && configure_pitch_control(device_id);
                if pitch_supported {
                    // An earlier session may have left the pitch anywhere, and the rate
                    // controller has to start from where it is.
                    let pitch = get_pitch(device_id).unwrap_or(1.0);
                    debug!("Capture pitch is {pitch} at start.");
                    processing_params.set_capture_clock_speed(pitch);
                    if samplerate == capture_samplerate && resampler.is_some() {
                        warn!("Needless 1:1 sample rate conversion active. Not needed since capture device supports rate adjust.");
                    } else if async_src && resampler.is_some() {
                        warn!("Async resampler not needed since capture device supports rate adjust. Consider switching to Sync type to save CPU time.");
                    }
                }

                let mut averager = countertimer::TimeAverage::new();
                let mut watcher_averager = countertimer::TimeAverage::new();
                let mut valuewatcher = countertimer::ValueWatcher::new(capture_samplerate as f32, RATE_CHANGE_THRESHOLD_VALUE, RATE_CHANGE_THRESHOLD_COUNT);
                let mut value_range = 0.0;
                let mut chunk_stats = ChunkStats{rms: vec![0.0; channels], peak: vec![0.0; channels]};
                let mut rms_values = Vec::new();
                let mut peak_values = Vec::new();
                let used_channels = capture_status.read().used_channels.clone();
                let mut channel_mask = Vec::with_capacity(channels);
                let mut rate_adjust = 0.0;
                // Sample rate measured over the last completed `rate_measure_interval` window,
                // kept separate from the short update cadence.
                let mut measured_rate = 0.0;
                let mut silence_counter = countertimer::SilenceCounter::new(silence_threshold, silence_timeout, capture_samplerate, chunksize);
                let mut state = ProcessingState::Running;
                let blockalign = 4*channels;
                // TODO check if this ever needs to be resized
                let mut data_buffer = vec![0u8; 4 * blockalign * capture_frames];
                let mut expected_chunk_nbr = 0;
                let mut prev_len = 0;
                debug!("Capture device ready and waiting.");
                match status_channel.send(StatusMessage::CaptureReady) {
                    Ok(()) => {}
                    Err(_err) => {}
                }
                barrier.wait();
                debug!("Capture device starts now!");
                match audio_unit.start() {
                    Ok(()) => {},
                    Err(err) => {
                        channel.send(AudioMessage::EndOfStream).unwrap_or(());
                        status_channel.send(StatusMessage::CaptureError(err.to_string() )).unwrap_or(());
                        return;
                    },
                }
                let thread_handle = match promote_current_thread_to_real_time(chunksize as u32, samplerate as u32) {
                    Ok(h) => {
                        debug!("Capture thread has real-time priority.");
                        Some(h)
                    }
                    Err(err) => {
                        warn!(
                            "Capture thread could not get real time priority, error: {err}."
                        );
                        None
                    }
                };
                audio_workgroup::join_current_thread("Capture");
                'deviceloop: loop {
                    match handle_capture_command(command_channel.try_recv(), &mut rate_adjust, &mut resampler, async_src, pitch_supported) {
                        CommandOutcome::Continue => {}
                        CommandOutcome::SetPitch(speed) => set_pitch(device_id, speed as f32),
                        CommandOutcome::Exit => {
                            send_capture_done(&channel, &status_channel);
                            break;
                        }
                        CommandOutcome::Disconnected => break,
                    }
                    match rate_rx.try_recv() {
                        Ok(rate) => {
                            debug!("Capture rate change event, new rate: {rate}.");
                            if rate as usize != capture_samplerate {
                                channel.send(AudioMessage::EndOfStream).unwrap_or(());
                                status_channel.send(StatusMessage::CaptureFormatChange(rate as usize)).unwrap_or(());
                                break;
                            }
                        },
                        Err(mpsc::TryRecvError::Empty) => {}
                        Err(mpsc::TryRecvError::Disconnected) => {
                            error!("Rate event queue closed!");
                            channel.send(AudioMessage::EndOfStream).unwrap_or(());
                            status_channel.send(StatusMessage::CaptureError("Rate listener channel closed".to_string())).unwrap_or(());
                            break;
                        }
                    }
                    if !alive_listener.is_alive() {
                        error!("Capture device is no longer alive");
                        status_channel.send(StatusMessage::CaptureError("Capture device is no longer alive".to_string())).unwrap_or(());
                        break 'deviceloop;
                    }
                    capture_frames = nbr_capture_frames(
                        &resampler,
                        capture_frames,
                    );
                    let capture_bytes = blockalign * capture_frames;
                    let mut tries = 0;
                    while device_consumer.occupied_len() < (blockalign * capture_frames) && tries < 50 {
                        trace!("Capture device needs more samples to make chunk, reading from channel.");
                        let _ = semaphore.wait_timeout(Duration::from_millis(20));
                        match rx_dev.try_recv() {
                            Ok((chunk_nbr, length_bytes)) => {
                                trace!("Received chunk, length {length_bytes} bytes.");
                                expected_chunk_nbr += 1;
                                if chunk_nbr > expected_chunk_nbr {
                                    warn!("Samples were dropped, missing {} buffers.", chunk_nbr-expected_chunk_nbr);
                                    expected_chunk_nbr = chunk_nbr;
                                }
                            }
                            Err(TryRecvError::Empty) => {
                                trace!("No new data from inner capture thread, try {tries} of 50.");
                            }
                            Err(TryRecvError::Disconnected) => {
                                error!("Channel is closed.");
                                channel.send(AudioMessage::EndOfStream).unwrap_or(());
                                status_channel.send(StatusMessage::CaptureError("Inner capture thread has exited.".to_string())).unwrap_or(());
                                return;
                            }
                        }
                        tries += 1;
                    }
                    if device_consumer.occupied_len() < (blockalign * capture_frames) {
                        measured_rate = 0.0;
                        if let Some(mut capture_status) = capture_status.try_write() {
                            capture_status.measured_samplerate = 0;
                            capture_status.signal_range = 0.0;
                            capture_status.rate_adjust = 0.0;
                            crate::update_capture_state(
                                &mut capture_status,
                                ProcessingState::Stalled,
                            );
                        }
                        else {
                            xtrace!("Capture status blocked, skip update.");
                        }
                        let msg = AudioMessage::Pause;
                        if channel.send(msg).is_err() {
                            info!("Processing thread has already stopped.");
                            break;
                        }
                        continue;
                    }
                    device_consumer.pop_slice(&mut data_buffer[0..capture_bytes]);
                    used_channels.copy_to(&mut channel_mask);
                    let mut chunk = buffer_to_chunk_rawbytes(
                        &data_buffer[0..capture_bytes],
                        channels,
                        &BinarySampleFormat::F32_LE,
                        capture_bytes,
                        &channel_mask,
                        false,
                    );
                    averager.add_value(capture_frames + device_consumer.occupied_len()/blockalign - prev_len/blockalign);
                    if let Some(capture_status) = capture_status.try_upgradable_read() {
                        if averager.larger_than_millis(capture_status.update_interval as u64)
                        {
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
                    watcher_averager.add_value(capture_frames + device_consumer.occupied_len()/blockalign - prev_len/blockalign);
                    if watcher_averager.larger_than_millis(rate_measure_interval)
                    {
                        let samples_per_sec = watcher_averager.average();
                        watcher_averager.restart();
                        let measured_rate_f = samples_per_sec;
                        measured_rate = measured_rate_f;
                        debug!(
                            "Rate watcher, measured sample rate is {measured_rate_f:.1} Hz."
                        );
                        let changed = valuewatcher.check_value(measured_rate_f as f32);
                        if changed {
                            warn!("sample rate change detected, last rate was {measured_rate_f} Hz.");
                            if stop_on_rate_change {
                                let msg = AudioMessage::EndOfStream;
                                channel.send(msg).unwrap_or(());
                                status_channel.send(StatusMessage::CaptureFormatChange(measured_rate_f as usize)).unwrap_or(());
                                break;
                            }
                        }
                    }
                    prev_len = device_consumer.occupied_len();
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
                        let msg = AudioMessage::Audio(chunk);
                        if channel.send(msg).is_err() {
                            info!("Processing thread has already stopped.");
                            break;
                        }
                    }
                    else if state == ProcessingState::Paused {
                        let msg = AudioMessage::Pause;
                        if channel.send(msg).is_err() {
                            info!("Processing thread has already stopped.");
                            break;
                        }
                    }
                }
                audio_workgroup::leave_current_thread();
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
            })?;
        Ok(Box::new(handle))
    }
}

/// Read the pitch, the inverse of [`set_pitch`].
///
/// BlackHole only adds the pitch control a moment after the clock source changes to
/// Internal Adjustable, so a read straight after [`configure_pitch_control`] can find no
/// such property. It is retried for up to half a second.
fn get_pitch(device_id: AudioDeviceID) -> Option<f64> {
    let property_address = AudioObjectPropertyAddress {
        mSelector: kAudioDevicePropertyStereoPan,
        mScope: kAudioObjectPropertyScopeOutput,
        mElement: kAudioObjectPropertyElementMain,
    };
    let mut status = 0;
    for _ in 0..10 {
        let mut pan: f32 = 0.0;
        let mut data_size = mem::size_of::<f32>() as u32;
        status = unsafe {
            AudioObjectGetPropertyData(
                device_id,
                NonNull::from(&property_address),
                0,
                null(),
                NonNull::from(&mut data_size),
                NonNull::from(&mut pan).cast(),
            )
        };
        if status == 0 {
            return Some(1.0 + 0.02 * (pan as f64 - 0.5));
        }
        thread::sleep(Duration::from_millis(50));
    }
    warn!("Unable to read the capture pitch, error code: {status}.");
    None
}

fn set_pitch(device_id: AudioDeviceID, pitch: f32) {
    let property_address = AudioObjectPropertyAddress {
        mSelector: kAudioDevicePropertyStereoPan,
        mScope: kAudioObjectPropertyScopeOutput,
        mElement: kAudioObjectPropertyElementMain,
    };
    let mut pan: f32 = (pitch - 1.0) * 50.0 + 0.5;
    pan = pan.clamp(0.0, 1.0);
    debug!("Setting capture pitch to: {pitch}, corresponding pan value: {pan}.");
    let data_size = mem::size_of::<f32>() as u32;
    let status = unsafe {
        AudioObjectSetPropertyData(
            device_id,
            NonNull::from(&property_address),
            0,
            null(),
            data_size,
            NonNull::from(&pan).cast(),
        )
    };
    if status != 0 {
        warn!("Unable to set pitch, error code: {status}.",);
    }
}

fn set_clock_source_index(device_id: AudioDeviceID, index: u32) -> bool {
    debug!("Changing capture device clock source to item with index {index}.");
    let property_address = AudioObjectPropertyAddress {
        mSelector: kAudioDevicePropertyClockSource,
        mScope: kAudioObjectPropertyScopeGlobal,
        mElement: kAudioObjectPropertyElementMain,
    };
    let data_size = mem::size_of::<u32>() as u32;
    let status = unsafe {
        AudioObjectSetPropertyData(
            device_id,
            NonNull::from(&property_address),
            0,
            null(),
            data_size,
            NonNull::from(&index).cast(),
        )
    };
    if status != 0 {
        warn!("Unable to set clock source, error code: {status}.");
        return false;
    }
    true
}

/*
fn get_clock_source_index(device_id: AudioDeviceID) -> Option<u32> {
    let property_address = AudioObjectPropertyAddress {
        mSelector: kAudioDevicePropertyClockSource,
        mScope: kAudioObjectPropertyScopeGlobal,
        mElement: kAudioObjectPropertyElementMain,
    };
    let index: u32 = 0;
    let data_size = mem::size_of::<u32>() as u32;
    let status = unsafe {
        AudioObjectGetPropertyData(
            device_id,
            &property_address as *const _,
            0,
            null(),
            &data_size as *const _ as *mut _,
            &index as *const _ as *mut _,
        )
    };
    if status != 0 {
        warn!("Unable to set clock source, error code: {}", status);
        return None;
    }
    Some(index)
}
*/

fn get_clock_source_names_and_ids(device_id: AudioDeviceID) -> (Vec<String>, Vec<u32>) {
    let mut names = Vec::new();
    let mut ids = Vec::new();

    let property_address = AudioObjectPropertyAddress {
        mSelector: kAudioDevicePropertyClockSources,
        mScope: kAudioObjectPropertyScopeGlobal,
        mElement: kAudioObjectPropertyElementMain,
    };

    let data_size = 0u32;
    let status = unsafe {
        AudioObjectGetPropertyDataSize(
            device_id,
            NonNull::from(&property_address),
            0,
            null(),
            NonNull::from(&data_size),
        )
    };
    if status == kAudioCodecUnknownPropertyError {
        info!("The capture device has no clock source control.");
        return (names, ids);
    }
    if status != 0 {
        warn!("Unable to read number of clock sources, error code: {status}.");
        return (names, ids);
    }
    let nbr_items = data_size / mem::size_of::<u32>() as u32;
    debug!("Capture device has {nbr_items} clock sources.");
    if nbr_items > 0 {
        let mut sources = vec![0u32; nbr_items as usize];
        let status = unsafe {
            AudioObjectGetPropertyData(
                device_id,
                NonNull::from(&property_address),
                0,
                null(),
                NonNull::from(&data_size),
                NonNull::new(sources.as_mut_ptr()).unwrap().cast(),
            )
        };
        if status != 0 {
            warn!("Unable to list clock sources, error code: {status}.");
            return (names, ids);
        }

        for id in sources.iter() {
            let name = get_item_name(device_id, *id);
            names.push(name);
            ids.push(*id)
        }
    }
    debug!("Available capture device clock source ids: {ids:?}, names: {names:?}.");
    (names, ids)
}

/// Get the clock source item for a device id.
fn get_item_name(device_id: AudioDeviceID, index: u32) -> String {
    let property_address = AudioObjectPropertyAddress {
        mSelector: kAudioDevicePropertyClockSourceNameForIDCFString,
        mScope: kAudioObjectPropertyScopeGlobal,
        mElement: kAudioObjectPropertyElementMain,
    };
    let mut index: u32 = index;
    let mut device_name: *mut CFString = null_mut();
    let data_out = AudioValueTranslation {
        mInputData: NonNull::from(&mut index).cast(),
        mInputDataSize: mem::size_of::<u32>() as u32,
        mOutputData: NonNull::from(&mut device_name).cast(),
        mOutputDataSize: mem::size_of::<&CFString>() as u32,
    };
    let data_size = mem::size_of::<AudioValueTranslation>() as u32;
    let status = unsafe {
        AudioObjectGetPropertyData(
            device_id,
            NonNull::from(&property_address),
            4,
            &index as *const _ as *const c_void,
            NonNull::from(&data_size),
            NonNull::from(&data_out).cast(),
        )
    };
    if status != 0 || device_name.is_null() {
        return "(unknown)".to_owned();
    }
    unsafe { device_name.as_ref().unwrap().to_string() }
}

fn configure_pitch_control(device_id: AudioDeviceID) -> bool {
    let (names, ids) = get_clock_source_names_and_ids(device_id);
    if names.is_empty() {
        return false;
    }
    match names.iter().position(|n| n == "Internal Adjustable") {
        Some(idx) => {
            info!("The capture device supports pitch control.");
            set_clock_source_index(device_id, ids[idx])
        }
        None => {
            info!("The capture device does not support pitch control.");
            false
        }
    }
}
