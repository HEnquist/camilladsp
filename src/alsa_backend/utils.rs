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

use crate::config::{AlsaSampleFormat, BinarySampleFormat};
use crate::{CaptureStatus, PlaybackStatus, Res, StatusMessage};
use alsa::card::Iter;
use alsa::ctl::{Ctl, ElemId, ElemIface, ElemType, ElemValue, PcmDeviceIter};
use alsa::device_name::HintIter;
use alsa::hctl::{Elem, HCtl};
use alsa::pcm::{Format, Frames, HwParams, State};
use alsa::{Card, Direction};
use alsa_sys;
use nix::errno::Errno;
use parking_lot::RwLock;
use std::ffi::CString;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use crate::ProcessingParameters;

use crate::STANDARD_RATES;

const CHANNEL_LIST_LIMIT: u32 = 32;
const CAPABILITY_PROBE_CHANNEL_LIMIT: u32 = 128;

#[derive(Debug)]
pub enum SupportedValues {
    Range(u32, u32),
    Discrete(Vec<u32>),
}

pub struct CaptureParams {
    pub channels: usize,
    pub sample_format: BinarySampleFormat,
    pub silence_timeout: f64,
    pub silence_threshold: f64,
    pub chunksize: usize,
    pub store_bytes_per_sample: usize,
    pub bytes_per_frame: usize,
    pub samplerate: usize,
    pub capture_samplerate: usize,
    pub async_src: bool,
    /// Rate adjust is enabled, and needs to know when each chunk was captured.
    pub rate_adjust: bool,
    pub capture_status: Arc<RwLock<CaptureStatus>>,
    pub stop_on_rate_change: bool,
    pub rate_measure_interval: f32,
    pub stop_on_inactive: bool,
    pub link_volume_control: Option<String>,
    pub link_mute_control: Option<String>,
    pub linked_volume_value: Option<f32>,
    pub linked_mute_value: Option<bool>,
}

pub struct PlaybackParams {
    pub channels: usize,
    pub target_level: usize,
    pub adjust_period: f32,
    pub adjust_enabled: bool,
    pub trim_backlog: bool,
    pub sample_format: BinarySampleFormat,
    pub playback_status: Arc<RwLock<PlaybackStatus>>,
    pub processing_params: Arc<ProcessingParameters>,
    pub bytes_per_frame: usize,
    pub samplerate: usize,
    pub chunksize: usize,
}

pub enum CaptureResult {
    Normal,
    Stalled,
    Done,
}

pub fn get_card_names(card: &Card, input: bool, names: &mut Vec<(String, String)>) -> Res<()> {
    let dir = if input {
        Direction::Capture
    } else {
        Direction::Playback
    };

    // Get a Ctl for the card
    let ctl_id = format!("hw:{}", card.get_index());
    let ctl = Ctl::new(&ctl_id, false)?;

    // Read card id and name
    let cardinfo = ctl.card_info()?;
    let card_id = cardinfo.get_id()?;
    let card_name = cardinfo.get_name()?;
    for device in PcmDeviceIter::new(&ctl) {
        let device = device?;
        // Read info from Ctl
        let pcm_info = ctl.pcm_info(device, 0, dir)?;

        // Read PCM name
        let pcm_name = pcm_info.get_name()?.to_string();

        // Loop through subdevices and get their names
        let subdevs = pcm_info.get_subdevices_count();
        for subdev in 0..subdevs {
            let pcm_info = ctl.pcm_info(device, subdev, dir)?;
            // Build the full device id
            let subdevice_id = format!("hw:{card_id},{device},{subdev}").to_string();

            // Get subdevice name and build a descriptive device name
            let subdev_name = pcm_info.get_subdevice_name()?;
            let name = format!("{card_name}, {pcm_name}, {subdev_name}").to_string();

            //println!("{} - {}", subdevice_id, name);
            names.push((subdevice_id, name))
        }
    }

    Ok(())
}

pub fn list_hw_devices(input: bool) -> Vec<(String, String)> {
    let mut names = Vec::new();
    let cards = Iter::new();
    for card in cards.flatten() {
        get_card_names(&card, input, &mut names).unwrap_or_default();
    }
    names
}

pub fn list_pcm_devices(input: bool) -> Vec<(String, String)> {
    let mut names = Vec::new();
    let hints = match HintIter::new_str(None, "pcm") {
        Ok(hints) => hints,
        Err(err) => {
            warn!("Unable to list the Alsa pcm devices: {err}");
            return names;
        }
    };
    let direction = if input {
        Direction::Capture
    } else {
        Direction::Playback
    };
    for hint in hints {
        if let Some(name) = hint.name
            && (hint.direction.is_none()
                || hint
                    .direction
                    .map(|dir| dir == direction)
                    .unwrap_or_default())
        {
            let description = hint.desc.unwrap_or(name.clone());
            names.push((name, description))
        }
    }
    names
}

pub fn list_device_names(input: bool) -> Vec<(String, String)> {
    let mut hw_names = list_hw_devices(input);
    let mut pcm_names = list_pcm_devices(input);
    hw_names.append(&mut pcm_names);
    hw_names
}

pub fn get_device_capabilities(
    device_name: &str,
    input: bool,
) -> Result<crate::AudioDeviceDescriptor, crate::DeviceError> {
    let direction = if input {
        Direction::Capture
    } else {
        Direction::Playback
    };

    let pcm = match alsa::PCM::new(device_name, direction, false) {
        Ok(p) => p,
        Err(e) => {
            let errno = Errno::from_raw(e.errno());
            return Err(match errno {
                Errno::EBUSY => crate::DeviceError::DeviceBusy(device_name.to_string()),
                Errno::ENOENT | Errno::ENODEV => {
                    crate::DeviceError::DeviceNotFound(device_name.to_string())
                }
                _ => crate::DeviceError::Other(format!("{e}")),
            });
        }
    };

    let hwp = HwParams::any(&pcm).map_err(|err| {
        crate::DeviceError::Other(format!(
            "Failed to query ALSA hardware parameters for '{device_name}': {err}"
        ))
    })?;
    let channel_values =
        supported_channel_values(&hwp, CAPABILITY_PROBE_CHANNEL_LIMIT).map_err(|err| {
            crate::DeviceError::Other(format!(
                "Failed to query ALSA channel limits for '{device_name}': {err}"
            ))
        })?;

    let mut channel_capabilities = Vec::new();
    for channels in channel_values {
        let mut samplerates = Vec::new();
        if let Ok(hwp_ch) = HwParams::any(&pcm)
            && hwp_ch.set_channels(channels).is_ok()
            && let Ok(rates_values) = list_samplerates(&hwp_ch)
        {
            let rates = match rates_values {
                SupportedValues::Discrete(r) => r,
                SupportedValues::Range(min, max) => STANDARD_RATES
                    .iter()
                    .filter(|&&r| r >= min && r <= max)
                    .copied()
                    .collect(),
            };

            for rate in rates {
                let mut formats = Vec::new();
                if let Ok(hwp_rate) = HwParams::any(&pcm)
                    && hwp_rate.set_channels(channels).is_ok()
                    && hwp_rate.set_rate(rate, alsa::ValueOr::Nearest).is_ok()
                    && hwp_rate.get_rate().ok() == Some(rate)
                    && let Ok(supported_formats) = list_formats(&hwp_rate)
                {
                    for fmt in supported_formats {
                        formats.push(alsa_format_to_str(fmt).to_string());
                    }
                }
                if !formats.is_empty() {
                    samplerates.push(crate::SamplerateCapability {
                        samplerate: rate as usize,
                        formats,
                    });
                }
            }
        }
        if !samplerates.is_empty() {
            channel_capabilities.push(crate::ChannelCapability {
                channels: channels as usize,
                samplerates,
            });
        }
    }

    Ok(crate::AudioDeviceDescriptor {
        name: device_name.to_string(),
        description: device_name.to_string(), // In ALSA we only have device_name as name
        capability_sets: vec![crate::DeviceCapabilitySet {
            mode: crate::CapabilityMode::Unified,
            capabilities: channel_capabilities,
        }],
    })
}

pub fn state_desc(state: u32) -> String {
    match state {
        alsa_sys::SND_PCM_STATE_OPEN => "SND_PCM_STATE_OPEN, Open".to_string(),
        alsa_sys::SND_PCM_STATE_SETUP => "SND_PCM_STATE_SETUP, Setup installed".to_string(),
        alsa_sys::SND_PCM_STATE_PREPARED => "SND_PCM_STATE_PREPARED, Ready to start".to_string(),
        alsa_sys::SND_PCM_STATE_RUNNING => "SND_PCM_STATE_RUNNING, Running".to_string(),
        alsa_sys::SND_PCM_STATE_XRUN => {
            "SND_PCM_STATE_XRUN, Stopped: underrun (playback) or overrun (capture) detected"
                .to_string()
        }
        alsa_sys::SND_PCM_STATE_DRAINING => {
            "SND_PCM_STATE_DRAINING, Draining: running (playback) or stopped (capture)".to_string()
        }
        alsa_sys::SND_PCM_STATE_PAUSED => "SND_PCM_STATE_PAUSED, Paused".to_string(),
        alsa_sys::SND_PCM_STATE_SUSPENDED => {
            "SND_PCM_STATE_SUSPENDED, Hardware is suspended".to_string()
        }
        alsa_sys::SND_PCM_STATE_DISCONNECTED => {
            "SND_PCM_STATE_DISCONNECTED, Hardware is disconnected".to_string()
        }
        _ => format!("Unknown state with number {state}"),
    }
}

/// The playback error for a stream that ends while the device is stalled.
/// What is left in the buffer is never played, so the stream did not end normally.
pub const STALLED_AT_END_OF_STREAM: &str =
    "Playback device was stalled at the end of the stream, the end was not played";

/// A non-blocking drain can return EAGAIN while the device still has audio to play.
pub fn drain_playback(pcmdevice: &alsa::PCM, samplerate: usize, cancelled: &AtomicBool) -> Res<()> {
    let (buffer_frames, _) = pcmdevice.get_params()?;
    let timeout = Duration::from_secs_f64(buffer_frames as f64 / samplerate as f64)
        + Duration::from_millis(200);
    let mut last_progress = Instant::now();
    let mut lowest_delay = Frames::MAX;
    while !cancelled.load(Ordering::Relaxed) && !crate::SHUTDOWN_REQUESTED.load(Ordering::Relaxed) {
        let status = pcmdevice.status()?;
        let state = status.get_state();
        if state == State::Setup {
            return Ok(());
        }
        if state != State::Draining {
            match pcmdevice.drain() {
                Err(err) if err.errno() == Errno::EAGAIN as i32 => (),
                result => return result.map_err(Into::into),
            }
            // Non-blocking dshare stays prepared if empty, or underruns after its last frame.
            if matches!(state, State::Prepared | State::XRun)
                && status.get_avail() >= buffer_frames as Frames
            {
                return Ok(());
            }
        }
        // The actual playback clock can run slower than the configured rate.
        let delay = status.get_delay();
        if matches!(state, State::Running | State::Draining) && delay < lowest_delay {
            lowest_delay = delay;
            last_progress = Instant::now();
        }
        if last_progress.elapsed() >= timeout {
            return Err("Timed out draining Alsa playback".into());
        }
        thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}

pub fn recover_suspended_pcm(pcmdevice: &alsa::PCM, direction: &str) -> Res<()> {
    warn!("{direction}: device is suspended, trying to resume");

    let mut attempt = 0usize;
    loop {
        match pcmdevice.resume() {
            Ok(()) => {
                info!("{direction}: resumed suspended ALSA device");
                return Ok(());
            }
            Err(err) => match Errno::from_raw(err.errno()) {
                Errno::EAGAIN => {
                    attempt += 1;
                    if attempt >= 200 {
                        warn!(
                            "{direction}: resume is still pending after {attempt} attempts, falling back to prepare"
                        );
                        break;
                    }
                    thread::sleep(Duration::from_millis(10));
                }
                errno => {
                    debug!("{direction}: resume failed with {errno:?}, falling back to prepare");
                    break;
                }
            },
        }
    }

    pcmdevice.prepare()?;
    Ok(())
}

/// Make sure a capture device is running.
/// Recover it after an overrun or a suspend, and start it if it is not running.
pub fn ensure_capture_running(pcmdevice: &alsa::PCM) -> Res<()> {
    let capture_state = pcmdevice.state_raw();
    if capture_state == alsa_sys::SND_PCM_STATE_XRUN as i32 {
        warn!("Prepare capture device");
        restart_capture_pcm(pcmdevice)
    } else if capture_state == alsa_sys::SND_PCM_STATE_SUSPENDED as i32 {
        resume_capture_pcm(pcmdevice)
    } else if capture_state < 0 {
        // This should never happen but sometimes does anyway,
        // for example if a USB device is unplugged.
        error!(
            "Alsa snd_pcm_state() of capture device returned an unexpected error: {capture_state}"
        );
        Err(Box::new(Errno::from_raw(-capture_state)))
    } else if capture_state != alsa_sys::SND_PCM_STATE_RUNNING as i32 {
        debug!(
            "Starting capture from state: {}",
            state_desc(capture_state as u32)
        );
        pcmdevice.start()?;
        Ok(())
    } else {
        Ok(())
    }
}

/// Prepare a capture device after an overrun and start it again.
/// A prepared capture device does not start by itself before it is read,
/// and polling it just times out, so it must be started explicitly.
pub fn restart_capture_pcm(pcmdevice: &alsa::PCM) -> Res<()> {
    trace!("snd_pcm_prepare");
    pcmdevice.prepare()?;
    pcmdevice.start()?;
    Ok(())
}

/// Resume a suspended capture device, and start it again unless the resume already did.
pub fn resume_capture_pcm(pcmdevice: &alsa::PCM) -> Res<()> {
    recover_suspended_pcm(pcmdevice, "Capture")?;
    if pcmdevice.state_raw() != alsa_sys::SND_PCM_STATE_RUNNING as i32 {
        pcmdevice.start()?;
    }
    Ok(())
}

/// When the capture device captured the last frame read from it so far.
/// That is now, less the frames it has captured since, which are waiting to be read.
/// Gives now if the device can not tell.
pub fn capture_time(pcmdevice: &alsa::PCM, samplerate: usize) -> Instant {
    let now = Instant::now();
    pcmdevice
        .avail()
        .ok()
        .filter(|avail| *avail > 0)
        .and_then(|avail| {
            now.checked_sub(Duration::from_secs_f64(avail as f64 / samplerate as f64))
        })
        .unwrap_or(now)
}

pub fn list_samplerates(hwp: &HwParams) -> Res<SupportedValues> {
    let min_rate = hwp.get_rate_min()?;
    let max_rate = hwp.get_rate_max()?;
    if min_rate == max_rate {
        // Only one rate is supported.
        return Ok(SupportedValues::Discrete(vec![min_rate]));
    } else if hwp.test_rate(min_rate + 1).is_ok() {
        // If min_rate + 1 is sipported, then this must be a range.
        return Ok(SupportedValues::Range(min_rate, max_rate));
    }
    let mut rates = Vec::with_capacity(STANDARD_RATES.len());
    // Loop through and test all the standard rates.
    for rate in STANDARD_RATES.iter() {
        if hwp.test_rate(*rate).is_ok() {
            rates.push(*rate);
        }
    }
    rates.shrink_to_fit();
    Ok(SupportedValues::Discrete(rates))
}

pub fn list_samplerates_as_text(hwp: &HwParams) -> String {
    let supported_rates_res = list_samplerates(hwp);
    if let Ok(rates) = supported_rates_res {
        format!("supported samplerates: {rates:?}")
    } else {
        "failed checking supported samplerates".to_string()
    }
}

fn supported_channel_values(hwp: &HwParams, limit: u32) -> Res<Vec<u32>> {
    let min_channels = hwp.get_channels_min()?;
    let max_channels = hwp.get_channels_max()?;
    if min_channels == max_channels {
        return Ok(vec![min_channels]);
    }

    let check_max = max_channels.min(limit);

    let mut channels = Vec::with_capacity((check_max - min_channels + 1) as usize);
    for chan in min_channels..=check_max {
        if hwp.test_channels(chan).is_ok() {
            channels.push(chan);
        }
    }
    channels.shrink_to_fit();
    Ok(channels)
}

pub fn list_nbr_channels(hwp: &HwParams) -> Res<(u32, u32, Vec<u32>)> {
    let min_channels = hwp.get_channels_min()?;
    let max_channels = hwp.get_channels_max()?;
    let channels = supported_channel_values(hwp, CHANNEL_LIST_LIMIT)?;
    Ok((min_channels, max_channels, channels))
}

pub fn list_channels_as_text(hwp: &HwParams) -> String {
    let min_ch = match hwp.get_channels_min() {
        Ok(value) => value,
        Err(_) => return "failed checking supported channels".to_string(),
    };
    let max_ch = match hwp.get_channels_max() {
        Ok(value) => value,
        Err(_) => return "failed checking supported channels".to_string(),
    };

    if min_ch == max_ch {
        return format!("supported channels: exactly {min_ch}");
    }

    match supported_channel_values(hwp, CHANNEL_LIST_LIMIT) {
        Ok(ch_list) => {
            let omitted_note = if CHANNEL_LIST_LIMIT < max_ch {
                format!(", channel counts above {CHANNEL_LIST_LIMIT} omitted")
            } else {
                String::new()
            };
            format!(
                "supported channels: discrete values {ch_list:?} (reported min: {min_ch}, max: {max_ch}{omitted_note})"
            )
        }
        Err(_) => "failed checking supported channels".to_string(),
    }
}

pub fn alsa_format_to_str(fmt: AlsaSampleFormat) -> &'static str {
    match fmt {
        AlsaSampleFormat::S16_LE => "S16_LE",
        AlsaSampleFormat::S24_3_LE => "S24_3_LE",
        AlsaSampleFormat::S24_4_LE => "S24_4_LE",
        AlsaSampleFormat::S32_LE => "S32_LE",
        AlsaSampleFormat::F32_LE => "F32_LE",
        AlsaSampleFormat::F64_LE => "F64_LE",
    }
}

pub fn list_formats(hwp: &HwParams) -> Res<Vec<AlsaSampleFormat>> {
    let mut formats = Vec::with_capacity(6);
    // Let's just check the formats supported by CamillaDSP
    if hwp.test_format(Format::s16()).is_ok() {
        formats.push(AlsaSampleFormat::S16_LE);
    }
    if hwp.test_format(Format::s24()).is_ok() {
        formats.push(AlsaSampleFormat::S24_4_LE);
    }
    if hwp.test_format(Format::S243LE).is_ok() {
        formats.push(AlsaSampleFormat::S24_3_LE);
    }
    if hwp.test_format(Format::s32()).is_ok() {
        formats.push(AlsaSampleFormat::S32_LE);
    }
    if hwp.test_format(Format::float()).is_ok() {
        formats.push(AlsaSampleFormat::F32_LE);
    }
    if hwp.test_format(Format::float64()).is_ok() {
        formats.push(AlsaSampleFormat::F64_LE);
    }
    formats.shrink_to_fit();
    Ok(formats)
}

pub fn pick_preferred_format(hwp: &HwParams) -> Option<AlsaSampleFormat> {
    // Start with integer formats, in descending quality
    if hwp.test_format(Format::s32()).is_ok() {
        return Some(AlsaSampleFormat::S32_LE);
    }
    // The two 24-bit formats are equivalent, the order does not matter
    if hwp.test_format(Format::S243LE).is_ok() {
        return Some(AlsaSampleFormat::S24_3_LE);
    }
    if hwp.test_format(Format::s24()).is_ok() {
        return Some(AlsaSampleFormat::S24_4_LE);
    }
    if hwp.test_format(Format::s16()).is_ok() {
        return Some(AlsaSampleFormat::S16_LE);
    }
    // float formats are unusual, try these last
    if hwp.test_format(Format::float()).is_ok() {
        return Some(AlsaSampleFormat::F32_LE);
    }
    if hwp.test_format(Format::float64()).is_ok() {
        return Some(AlsaSampleFormat::F64_LE);
    }
    None
}

pub fn list_formats_as_text(hwp: &HwParams) -> String {
    let supported_formats_res = list_formats(hwp);
    if let Ok(formats) = supported_formats_res {
        format!("supported sample formats: {formats:?}")
    } else {
        "failed checking supported sample formats".to_string()
    }
}

pub struct ElemData<'a> {
    element: Elem<'a>,
    numid: u32,
}

impl<'a> ElemData<'a> {
    pub fn into_element(self) -> Elem<'a> {
        self.element
    }

    fn id(&self) -> ElemId {
        self.element.get_id().expect("only fails if out of memory")
    }

    pub fn read_as_int(&self) -> Option<i32> {
        self.element
            .read()
            .ok()
            .and_then(|elval| elval.get_integer(0))
    }

    pub fn read_as_bool(&self) -> Option<bool> {
        self.element
            .read()
            .ok()
            .and_then(|elval| elval.get_boolean(0))
    }

    pub fn read_volume_in_db(&self, ctl: &Ctl) -> Option<f32> {
        self.read_as_int().and_then(|intval| {
            ctl.convert_to_db(&self.id(), intval as i64)
                .ok()
                .map(|v| v.to_db())
        })
    }

    pub fn write_volume_in_db(&self, ctl: &Ctl, value: f32) {
        let intval = ctl.convert_from_db(
            &self.id(),
            alsa::mixer::MilliBel::from_db(value),
            alsa::Round::Floor,
        );
        if let Ok(val) = intval {
            self.write_as_int(val as i32);
        }
    }

    pub fn write_as_int(&self, value: i32) {
        let mut elval = ElemValue::new(ElemType::Integer).expect("only fails if out of memory");
        if elval.set_integer(0, value).is_some() {
            self.element.write(&elval).unwrap_or_default();
        }
    }

    pub fn write_as_bool(&self, value: bool) {
        let mut elval = ElemValue::new(ElemType::Boolean).expect("only fails if out of memory");
        if elval.set_boolean(0, value).is_some() {
            self.element.write(&elval).unwrap_or_default();
        }
    }
}

#[derive(Default)]
pub struct CaptureElements<'a> {
    pub loopback_active: Option<ElemData<'a>>,
    // pub loopback_rate: Option<ElemData<'a>>,
    // pub loopback_format: Option<ElemData<'a>>,
    // pub loopback_channels: Option<ElemData<'a>>,
    pub gadget_rate: Option<ElemData<'a>>,
    pub volume: Option<ElemData<'a>>,
    pub mute: Option<ElemData<'a>>,
}

pub struct FileDescriptors {
    pub fds: Vec<alsa::poll::pollfd>,
    pub nbr_pcm_fds: usize,
}

#[derive(Debug)]
pub struct PollResult {
    pub poll_res: usize,
    pub pcm: bool,
    pub ctl: bool,
}

impl FileDescriptors {
    pub fn wait(&mut self, timeout: i32) -> alsa::Result<PollResult> {
        let nbr_ready = alsa::poll::poll(&mut self.fds, timeout)?;
        trace!("Got {nbr_ready} ready fds");
        let mut nbr_found = 0;
        let mut pcm_res = false;
        for fd in self.fds.iter().take(self.nbr_pcm_fds) {
            if fd.revents > 0 {
                pcm_res = true;
                nbr_found += 1;
                if nbr_found == nbr_ready {
                    // We are done, let's return early

                    return Ok(PollResult {
                        poll_res: nbr_ready,
                        pcm: pcm_res,
                        ctl: false,
                    });
                }
            }
        }
        // There were other ready file descriptors than PCM, must be controls
        Ok(PollResult {
            poll_res: nbr_ready,
            pcm: pcm_res,
            ctl: true,
        })
    }
}

pub fn process_events(
    ctl: &Ctl,
    elems: &CaptureElements,
    status_channel: &crossbeam_channel::Sender<StatusMessage>,
    params: &mut CaptureParams,
    processing_params: &Arc<ProcessingParameters>,
) -> CaptureResult {
    while let Ok(Some(ev)) = ctl.read() {
        let nid = ev.get_id().get_numid();
        debug!("Event from numid {nid}");
        let action = get_event_action(nid, elems, ctl, params);
        match action {
            EventAction::SourceInactive => {
                if params.stop_on_inactive {
                    debug!(
                        "Stopping, capture device is inactive and stop_on_inactive is set to true"
                    );
                    status_channel
                        .send(StatusMessage::CaptureDone)
                        .unwrap_or_default();
                    return CaptureResult::Done;
                }
            }
            EventAction::FormatChange(value) => {
                debug!("Stopping, capture device sample format changed");
                status_channel
                    .send(StatusMessage::CaptureFormatChange(value))
                    .unwrap_or_default();
                return CaptureResult::Done;
            }
            EventAction::SetVolume(vol) => {
                debug!("Alsa volume change event, set main fader to {vol} dB");
                processing_params.set_target_volume(0, vol);
                params.linked_volume_value = Some(vol);
                //status_channel
                //    .send(StatusMessage::SetVolume(vol))
                //    .unwrap_or_default();
            }
            EventAction::SetMute(mute) => {
                debug!("Alsa mute change event, set mute state to {mute}");
                processing_params.set_mute(0, mute);
                params.linked_mute_value = Some(mute);
                //status_channel
                //    .send(StatusMessage::SetMute(mute))
                //    .unwrap_or_default();
            }
            EventAction::None => {}
        }
    }
    CaptureResult::Normal
}

pub enum EventAction {
    None,
    SetVolume(f32),
    SetMute(bool),
    FormatChange(usize),
    SourceInactive,
}

pub fn get_event_action(
    numid: u32,
    elems: &CaptureElements,
    ctl: &Ctl,
    params: &mut CaptureParams,
) -> EventAction {
    if let Some(eldata) = &elems.loopback_active
        && eldata.numid == numid
    {
        let value = eldata.read_as_bool();
        debug!("Loopback active: {value:?}");
        if let Some(active) = value {
            if active {
                return EventAction::None;
            }
            return EventAction::SourceInactive;
        }
    }
    // Include this if the notify functionality of the loopback gets fixed
    /*
    if let Some(eldata) = &elems.loopback_rate {
        if eldata.numid == numid {
            let value = eldata.read_as_int();
            debug!("Gadget rate: {:?}", value);
            if let Some(rate) = value {
                debug!("Loopback rate: {}", rate);
                return EventAction::FormatChange(rate);
            }
        }
    }
    if let Some(eldata) = &elems.loopback_format {
        if eldata.numid == numid {
            let value = eldata.read_as_int();
            debug!("Gadget rate: {:?}", value);
            if let Some(format) = value {
                debug!("Loopback format: {}", format);
                return EventAction::FormatChange(TODO add sample format!);
            }
        }
    }
    if let Some(eldata) = &elems.loopback_channels {
        if eldata.numid == numid {
            debug!("Gadget rate: {:?}", value);
            if let Some(chans) = value {
                debug!("Loopback channels: {}", chans);
                return EventAction::FormatChange(TODO add channels!);
            }
        }
    } */
    if let Some(eldata) = &elems.volume
        && eldata.numid == numid
    {
        let vol_db = eldata.read_volume_in_db(ctl);
        debug!("Mixer volume control: {vol_db:?} dB");
        if let Some(vol) = vol_db {
            params.linked_volume_value = Some(vol);
            return EventAction::SetVolume(vol);
        }
    }
    if let Some(eldata) = &elems.mute
        && eldata.numid == numid
    {
        let active = eldata.read_as_bool();
        debug!("Mixer switch active: {active:?}");
        if let Some(active_val) = active {
            params.linked_mute_value = Some(!active_val);
            return EventAction::SetMute(!active_val);
        }
    }
    if let Some(eldata) = &elems.gadget_rate
        && eldata.numid == numid
    {
        let value = eldata.read_as_int();
        debug!("Gadget rate: {value:?}");
        if let Some(rate) = value {
            if rate == 0 {
                return EventAction::SourceInactive;
            }
            if rate as usize != params.capture_samplerate {
                return EventAction::FormatChange(rate as usize);
            }
            debug!("Capture device resumed with unchanged sample rate");
            return EventAction::None;
        }
    }
    trace!("Ignoring event from control with numid {numid}");
    EventAction::None
}

impl<'a> CaptureElements<'a> {
    pub fn find_elements(
        &mut self,
        h: &'a HCtl,
        device: u32,
        subdevice: u32,
        volume_name: &Option<String>,
        mute_name: &Option<String>,
    ) {
        self.loopback_active = find_elem(
            h,
            ElemIface::PCM,
            Some(device),
            Some(subdevice),
            "PCM Slave Active",
        );
        // self.loopback_rate = find_elem(h, ElemIface::PCM, device, subdevice, "PCM Slave Rate");
        // self.loopback_format = find_elem(h, ElemIface::PCM, device, subdevice, "PCM Slave Format");
        // self.loopback_channels = find_elem(h, ElemIface::PCM, device, subdevice, "PCM Slave Channels");
        self.gadget_rate = find_elem(
            h,
            ElemIface::PCM,
            Some(device),
            Some(subdevice),
            "Capture Rate",
        );
        self.volume = volume_name
            .as_ref()
            .and_then(|name| find_elem(h, ElemIface::Mixer, None, None, name));
        self.mute = mute_name
            .as_ref()
            .and_then(|name| find_elem(h, ElemIface::Mixer, None, None, name));
    }
}

/// Open and load the HCtl interface of a card. Returns `None` if the device has no card,
/// or if the control interface could not be opened or loaded.
pub fn open_card_hctl(card: i32, nonblock: bool) -> Option<HCtl> {
    if card < 0 {
        return None;
    }
    let h = match HCtl::new(&format!("hw:{card}"), nonblock) {
        Ok(h) => h,
        Err(err) => {
            warn!("Unable to open HCtl for card {card}: {err}");
            return None;
        }
    };
    if let Err(err) = h.load() {
        warn!("Unable to load HCtl for card {card}: {err}");
        return None;
    }
    Some(h)
}

/// Open the Ctl interface of a card and subscribe to events. Returns `None` if the device
/// has no card, or if opening or subscribing fails.
pub fn open_card_ctl(card: i32, nonblock: bool) -> Option<Ctl> {
    if card < 0 {
        return None;
    }
    let c = match Ctl::new(&format!("hw:{card}"), nonblock) {
        Ok(c) => c,
        Err(err) => {
            warn!("Unable to open Ctl for card {card}: {err}");
            return None;
        }
    };
    if let Err(err) = c.subscribe_events(true) {
        warn!("Unable to subscribe to Ctl events for card {card}: {err}");
        return None;
    }
    Some(c)
}

/// Handle the pending events of an HCtl. Only a card that is gone is an error. Other errors,
/// such as an event for a control that alsa-lib does not know about, do not affect the audio
/// and are only logged.
pub fn handle_hctl_events(h: &HCtl) -> Res<()> {
    match h.handle_events() {
        Ok(ev) => trace!("hctl handle events {ev}"),
        Err(err) if Errno::from_raw(err.errno()) == Errno::ENODEV => return Err(Box::new(err)),
        Err(err) => warn!("Error when handling control events: {err}"),
    }
    Ok(())
}

/// The playback pitch control of a UAC2 gadget, if `pcmdevice` has one.
pub fn find_playback_pitch<'a>(h: &'a HCtl, pcmdevice: &alsa::PCM) -> Option<Elem<'a>> {
    let pcminfo = pcmdevice.info().ok()?;
    find_elem(
        h,
        ElemIface::PCM,
        Some(pcminfo.get_device()),
        Some(pcminfo.get_subdevice()),
        "Playback Pitch 1000000",
    )
    .map(ElemData::into_element)
}

pub fn find_elem<'a>(
    hctl: &'a HCtl,
    iface: ElemIface,
    device: Option<u32>,
    subdevice: Option<u32>,
    name: &str,
) -> Option<ElemData<'a>> {
    let mut elem_id = ElemId::new(iface);
    if let Some(dev) = device {
        elem_id.set_device(dev);
    }
    if let Some(subdev) = subdevice {
        elem_id.set_subdevice(subdev);
    }
    let c_name = CString::new(name).ok()?;
    elem_id.set_name(&c_name);
    let element = hctl.find_elem(&elem_id);
    debug!("Look up element with name {name}");
    element.map(|e| {
        let numid = e.get_id().map(|id| id.get_numid()).unwrap_or_default();
        debug!("Found element with name {name} and numid {numid}");
        ElemData { element: e, numid }
    })
}

pub fn sync_linked_controls(
    processing_params: &Arc<ProcessingParameters>,
    capture_params: &mut CaptureParams,
    elements: &mut CaptureElements,
    ctl: &Option<Ctl>,
) {
    if let Some(c) = ctl {
        if let Some(vol) = capture_params.linked_volume_value {
            let target_vol = processing_params.target_volume(0);
            if (vol - target_vol).abs() > 0.1 {
                debug!("Updating linked volume control to {target_vol} dB");
            }
            if let Some(vol_elem) = &elements.volume {
                vol_elem.write_volume_in_db(c, target_vol);
            }
        }
        if let Some(mute) = capture_params.linked_mute_value {
            let target_mute = processing_params.is_mute(0);
            if mute != target_mute {
                debug!("Updating linked switch control to {}", !target_mute);
                if let Some(mute_elem) = &elements.mute {
                    mute_elem.write_as_bool(!target_mute);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_card_controls_return_none_without_panicking() {
        assert!(open_card_hctl(-1, false).is_none());
        assert!(open_card_ctl(-1, true).is_none());
        assert!(open_card_hctl(999, false).is_none());
        assert!(open_card_ctl(999, true).is_none());
    }
}
