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

//! Volume and mute behaviour as heard at the output.
//!
//! Every test drives the faders one chunk at a time, the way the pipeline does, and records the
//! gain a `Volume` filter applies to each sample. The checks are on that gain, not on the
//! internal ramp state, so they hold whatever way the ramps are implemented.
//!
//! The chunks are 10 ms long and the ramps 100 ms, so a ramp takes ten chunks.

use super::*;
use crate::ToF64;
use crate::filters::Filter;
use crate::filters::basicfilters::Volume;

const SAMPLERATE: usize = 1000;
const CHUNKSIZE: usize = 10;
const RAMP_MS: f32 = 100.0;
const RAMP_CHUNKS: usize = 10;
const NO_LIMIT: f32 = 50.0;

const MAIN: usize = 0;
const AUX1: usize = 1;

/// Relative tolerance for comparing gains that went through the dB ramp at f32 precision.
const TOLERANCE: f64 = 1e-5;

type Chunks = Vec<Vec<f64>>;

/// Main takes its settings from the devices section, Aux1 from its Volume filter.
fn config(ramp_time_ms: f32, limit: f32) -> config::Configuration {
    let yaml = format!(
        "
devices:
  samplerate: {SAMPLERATE}
  chunksize: {CHUNKSIZE}
  volume_ramp_time_ms: {ramp_time_ms}
  volume_limit: {limit}
  capture: {{type: Stdin, channels: 1, format: S16_LE}}
  playback: {{type: Stdout, channels: 1, format: S16_LE}}
filters:
  aux1:
    type: Volume
    parameters: {{fader: Aux1, ramp_time_ms: {ramp_time_ms}, limit: {limit}}}
pipeline:
  - type: Filter
    names: [aux1]
"
    );
    yaml_serde::from_str(&yaml).unwrap()
}

/// The faders, and a Volume filter on one of them that records the gain of every sample.
struct Rig {
    params: Arc<ProcessingParameters>,
    faders: Faders,
    volume: Volume,
    fader: usize,
}

impl Rig {
    fn new(fader: usize, ramp_time_ms: f32, limit: f32) -> Self {
        Self::with_params(
            fader,
            ramp_time_ms,
            limit,
            Arc::new(ProcessingParameters::default()),
        )
    }

    fn with_params(
        fader: usize,
        ramp_time_ms: f32,
        limit: f32,
        params: Arc<ProcessingParameters>,
    ) -> Self {
        let faders = Faders::from_config(&config(ramp_time_ms, limit), params.clone());
        let volume = Volume::new("volume", fader, CHUNKSIZE, faders.levels());
        Self {
            params,
            faders,
            volume,
            fader,
        }
    }

    /// New faders on the same shared state, the way the processing thread rebuilds the
    /// pipeline after a config change.
    fn rebuild(&self, ramp_time_ms: f32, limit: f32) -> Self {
        self.params.sync_volumes_to_target();
        Self::with_params(self.fader, ramp_time_ms, limit, self.params.clone())
    }

    /// Apply a config reload that changes ramp time and limit.
    fn reload(&mut self, ramp_time_ms: f32, limit: f32) {
        self.faders.update_parameters(&config(ramp_time_ms, limit));
    }

    fn set_volume(&self, volume: f32) {
        self.params.set_target_volume(self.fader, volume);
    }

    fn set_mute(&self, mute: bool) {
        self.params.set_mute(self.fader, mute);
    }

    /// Audio stops flowing, as when capture pauses.
    fn pause(&self) {
        self.params.bump_pause_count();
    }

    /// Process one chunk, and return the gain applied to each sample.
    fn chunk(&mut self) -> Vec<f64> {
        self.faders.prepare_chunk();
        let mut waveform = vec![1.0 as CamillaFloat; CHUNKSIZE];
        self.volume.process_waveform(&mut waveform);
        waveform.into_iter().map(|gain| gain.to_f64()).collect()
    }

    fn run(&mut self, chunks: usize) -> Chunks {
        (0..chunks).map(|_| self.chunk()).collect()
    }

    /// Run long enough for any ramp to finish.
    fn settle(&mut self) {
        self.run(RAMP_CHUNKS + 2);
    }
}

fn samples(chunks: &[Vec<f64>]) -> impl Iterator<Item = f64> + '_ {
    chunks.iter().flatten().copied()
}

fn db(gain: f64) -> f64 {
    20.0 * gain.log10()
}

fn gain(db: f32) -> f64 {
    db_to_linear(db as f64)
}

fn is_silent(chunks: &[Vec<f64>]) -> bool {
    samples(chunks).all(|gain| gain == 0.0)
}

fn assert_silent(chunks: &[Vec<f64>], what: &str) {
    let loudest = samples(chunks).fold(0.0, f64::max);
    assert!(
        is_silent(chunks),
        "{what}: expected silence, loudest sample at {:.1} dB",
        db(loudest)
    );
}

fn assert_at_most(chunks: &[Vec<f64>], limit_db: f32, what: &str) {
    let loudest = samples(chunks).fold(0.0, f64::max);
    assert!(
        loudest <= gain(limit_db) * (1.0 + TOLERANCE),
        "{what}: loudest sample at {:.2} dB, above {limit_db} dB",
        db(loudest)
    );
}

fn assert_level(chunk: &[f64], level_db: f32, what: &str) {
    for (n, sample) in chunk.iter().enumerate() {
        assert!(
            (sample / gain(level_db) - 1.0).abs() < TOLERANCE,
            "{what}: sample {n} at {:.2} dB, expected {level_db} dB",
            db(*sample)
        );
    }
}

/// The first chunk index from which everything is silent, if any.
fn silent_from(chunks: &[Vec<f64>]) -> Option<usize> {
    (0..chunks.len())
        .find(|&start| is_silent(&chunks[start..]))
        .filter(|&start| start < chunks.len())
}

fn assert_never_rises(chunks: &[Vec<f64>], what: &str) {
    let all: Vec<f64> = samples(chunks).collect();
    for (n, pair) in all.windows(2).enumerate() {
        assert!(
            pair[1] <= pair[0] * (1.0 + TOLERANCE),
            "{what}: gain rises from {:.2} dB to {:.2} dB at sample {}",
            db(pair[0]),
            db(pair[1]),
            n + 1
        );
    }
}

fn assert_never_falls(chunks: &[Vec<f64>], what: &str) {
    let all: Vec<f64> = samples(chunks).collect();
    for (n, pair) in all.windows(2).enumerate() {
        assert!(
            pair[1] >= pair[0] * (1.0 - TOLERANCE),
            "{what}: gain falls from {:.2} dB to {:.2} dB at sample {}",
            db(pair[0]),
            db(pair[1]),
            n + 1
        );
    }
}

/// No step between neighbouring samples is larger than `max_db`, so there is no jump in level.
fn assert_smooth(chunks: &[Vec<f64>], max_db: f64, what: &str) {
    let all: Vec<f64> = samples(chunks).collect();
    for (n, pair) in all.windows(2).enumerate() {
        let step = (db(pair[1]) - db(pair[0])).abs();
        assert!(
            step <= max_db,
            "{what}: {step:.2} dB jump from {:.2} dB to {:.2} dB at sample {}",
            db(pair[0]),
            db(pair[1]),
            n + 1
        );
    }
}

// ---- A settled mute stays silent ----

/// Changing the volume while muted must not lift the mute, not even to -100 dB for one ramp.
/// See issue #592.
#[test]
fn settled_mute_stays_silent_through_a_volume_change() {
    let mut rig = Rig::new(MAIN, RAMP_MS, NO_LIMIT);
    rig.set_volume(-30.0);
    rig.settle();
    rig.set_mute(true);
    rig.settle();
    assert_silent(&rig.run(2), "settled mute");

    rig.set_volume(-36.0);
    assert_silent(&rig.run(2 * RAMP_CHUNKS), "after the volume change");
}

/// A limit change on a muted fader changes the limited target, and must not lift the mute.
#[test]
fn settled_mute_stays_silent_through_a_limit_change() {
    let mut rig = Rig::new(AUX1, RAMP_MS, NO_LIMIT);
    rig.set_mute(true);
    rig.settle();

    rig.reload(RAMP_MS, -40.0);
    assert_silent(&rig.run(2 * RAMP_CHUNKS), "after lowering the limit");
    rig.reload(RAMP_MS, NO_LIMIT);
    assert_silent(&rig.run(2 * RAMP_CHUNKS), "after raising the limit");
}

#[test]
fn settled_mute_stays_silent_through_a_ramp_time_change() {
    let mut rig = Rig::new(AUX1, RAMP_MS, NO_LIMIT);
    rig.set_mute(true);
    rig.settle();

    rig.reload(2.0 * RAMP_MS, NO_LIMIT);
    assert_silent(&rig.run(3 * RAMP_CHUNKS), "after the ramp time change");
}

/// A pipeline rebuild, for example after loading a new config, builds new faders on the same
/// shared state. A fader that was muted must stay silent.
#[test]
fn settled_mute_stays_silent_through_a_rebuild() {
    let mut rig = Rig::new(MAIN, RAMP_MS, NO_LIMIT);
    rig.set_volume(-20.0);
    rig.settle();
    rig.set_mute(true);
    rig.settle();

    rig.set_volume(-26.0);
    rig.run(2);

    let mut rebuilt = rig.rebuild(RAMP_MS, NO_LIMIT);
    assert_silent(&rebuilt.run(2 * RAMP_CHUNKS), "after the rebuild");

    // And the volume is still there to return to.
    rebuilt.set_mute(false);
    rebuilt.settle();
    assert_level(&rebuilt.chunk(), -26.0, "after unmuting");
}

/// A rebuild during a mute fade may end the fade early, but must not make it louder.
#[test]
fn mute_fade_never_rises_through_a_rebuild() {
    let mut rig = Rig::new(MAIN, RAMP_MS, NO_LIMIT);
    rig.set_mute(true);
    let mut chunks = rig.run(3);
    let mut rebuilt = rig.rebuild(RAMP_MS, NO_LIMIT);
    chunks.extend(rebuilt.run(2 * RAMP_CHUNKS));
    assert_never_rises(&chunks, "mute fade");
    assert!(silent_from(&chunks).is_some_and(|n| n <= RAMP_CHUNKS));
}

// ---- A mute fade ends on time ----

/// A mute fade is silent from the chunk after its last ramp chunk, and no edit to the volume
/// made during the fade delays that. See issue #592.
#[test]
fn mute_fade_ends_on_time_through_a_volume_change() {
    for new_volume in [-6.0, 10.0] {
        let mut rig = Rig::new(MAIN, RAMP_MS, NO_LIMIT);
        rig.set_mute(true);
        let mut chunks = rig.run(3);
        rig.set_volume(new_volume);
        chunks.extend(rig.run(2 * RAMP_CHUNKS));
        assert_eq!(
            silent_from(&chunks),
            Some(RAMP_CHUNKS),
            "volume changed to {new_volume} dB during the fade"
        );
        assert_never_rises(&chunks, "mute fade");
    }
}

/// Lowering the limit during a mute fade applies the new ceiling at once, and the fade still
/// ends on time. From the review of PR #593.
#[test]
fn mute_fade_ends_on_time_through_a_lowered_limit() {
    let mut rig = Rig::new(AUX1, RAMP_MS, NO_LIMIT);
    rig.set_mute(true);
    let mut chunks = rig.run(1);
    rig.reload(RAMP_MS, -40.0);
    let after = rig.run(2 * RAMP_CHUNKS);
    assert_at_most(&after, -40.0, "after lowering the limit");
    chunks.extend(after);
    assert_eq!(silent_from(&chunks), Some(RAMP_CHUNKS));
    assert_never_rises(&chunks, "mute fade");
}

#[test]
fn mute_fade_ends_on_time_through_a_raised_limit() {
    let mut rig = Rig::new(AUX1, RAMP_MS, -20.0);
    rig.set_mute(true);
    let mut chunks = rig.run(3);
    rig.reload(RAMP_MS, NO_LIMIT);
    chunks.extend(rig.run(2 * RAMP_CHUNKS));
    assert_eq!(silent_from(&chunks), Some(RAMP_CHUNKS));
    assert_never_rises(&chunks, "mute fade");
}

/// Raising a limit that was below the mute level lifts the target above it, and the mute fade
/// must still not get louder. From the review of PR #593.
#[test]
fn mute_fade_never_rises_through_a_released_deep_limit() {
    let mut rig = Rig::new(AUX1, RAMP_MS, 0.0);
    rig.set_mute(true);
    let mut chunks = rig.run(1);
    rig.reload(RAMP_MS, -120.0);
    chunks.extend(rig.run(4));
    rig.reload(RAMP_MS, 0.0);
    chunks.extend(rig.run(2 * RAMP_CHUNKS));
    assert_never_rises(&chunks, "mute fade");
    assert_eq!(silent_from(&chunks), Some(RAMP_CHUNKS));
}

// ---- Limits ----

/// A lowered limit caps the level from the next chunk, also in the middle of a ramp that is
/// heading below the new limit anyway.
#[test]
fn lowered_limit_caps_a_ramp_down() {
    let mut rig = Rig::new(AUX1, RAMP_MS, NO_LIMIT);
    rig.set_volume(-50.0);
    rig.run(2);
    rig.reload(RAMP_MS, -20.0);
    let after = rig.run(2 * RAMP_CHUNKS);
    assert_at_most(&after, -20.0, "after lowering the limit");
    assert_level(after.last().unwrap(), -50.0, "settled");
}

#[test]
fn lowered_limit_caps_a_ramp_up() {
    let mut rig = Rig::new(AUX1, RAMP_MS, NO_LIMIT);
    rig.set_volume(-60.0);
    rig.settle();
    rig.set_volume(0.0);
    rig.run(3);
    rig.reload(RAMP_MS, -40.0);
    let after = rig.run(2 * RAMP_CHUNKS);
    assert_at_most(&after, -40.0, "after lowering the limit");
    assert_level(after.last().unwrap(), -40.0, "settled");
}

/// A lowered limit turns a running ramp towards it, and the ramp still ends when it was going
/// to. From the review of PR #593.
#[test]
fn lowered_limit_keeps_the_end_of_a_ramp_up() {
    let mut rig = Rig::new(AUX1, RAMP_MS, NO_LIMIT);
    rig.set_volume(-60.0);
    rig.settle();
    rig.set_volume(0.0);
    rig.run(3);
    rig.reload(RAMP_MS, -20.0);
    let after = rig.run(2 * RAMP_CHUNKS);
    assert_level(&after[RAMP_CHUNKS - 3], -20.0, "at the end of the ramp");
}

/// A reload that changes both the ramp time and the limit restarts the ramp at the new speed,
/// and the restarted ramp must respect the new limit.
#[test]
fn lowered_limit_caps_a_ramp_with_a_new_ramp_time() {
    let mut rig = Rig::new(AUX1, RAMP_MS, NO_LIMIT);
    rig.set_volume(-50.0);
    rig.run(2);
    rig.reload(2.0 * RAMP_MS, -20.0);
    let after = rig.run(3 * RAMP_CHUNKS);
    assert_at_most(&after, -20.0, "after lowering the limit");
    assert_level(after.last().unwrap(), -50.0, "settled");
}

#[test]
fn lowered_limit_caps_a_settled_level() {
    let mut rig = Rig::new(AUX1, RAMP_MS, NO_LIMIT);
    rig.settle();
    rig.reload(RAMP_MS, -40.0);
    for chunk in rig.run(2 * RAMP_CHUNKS) {
        assert_level(&chunk, -40.0, "after lowering the limit");
    }
}

/// The limit is a ceiling, also when it moves by less than a volume change has to before it
/// counts. From the review of PR #593.
#[test]
fn slightly_lowered_limit_caps_a_settled_level() {
    let mut rig = Rig::new(AUX1, RAMP_MS, 0.0);
    rig.settle();
    rig.reload(RAMP_MS, -0.005);
    for chunk in rig.run(3) {
        assert_level(&chunk, -0.005, "after lowering the limit");
    }
}

/// Raising the limit again ramps up to the volume that was asked for.
#[test]
fn raised_limit_ramps_up_to_the_volume() {
    let mut rig = Rig::new(AUX1, RAMP_MS, -40.0);
    rig.settle();
    rig.reload(RAMP_MS, NO_LIMIT);
    let after = rig.run(RAMP_CHUNKS + 2);
    assert_never_falls(&after, "ramp up");
    assert_smooth(&after, 0.5, "ramp up");
    assert_level(after.last().unwrap(), 0.0, "settled");
}

// ---- Unmuting ----

/// Unmuting goes to the volume set while muted, and fades in without a jump.
#[test]
fn unmute_goes_to_the_volume_set_while_muted() {
    let mut rig = Rig::new(MAIN, RAMP_MS, NO_LIMIT);
    rig.set_mute(true);
    rig.settle();
    rig.set_volume(-12.0);
    assert_silent(&rig.run(3), "muted");

    rig.set_mute(false);
    let after = rig.run(RAMP_CHUNKS + 2);
    assert_never_falls(&after, "unmute fade");
    assert!(
        db(after[0][0]) < -80.0,
        "unmute fade starts at {:.1} dB",
        db(after[0][0])
    );
    assert_level(after.last().unwrap(), -12.0, "settled");
}

/// Unmuting during a mute fade turns around from the level reached, without a jump.
#[test]
fn unmute_during_a_mute_fade_turns_around_smoothly() {
    let mut rig = Rig::new(MAIN, RAMP_MS, NO_LIMIT);
    rig.set_mute(true);
    let mut chunks = rig.run(4);
    rig.set_mute(false);
    chunks.extend(rig.run(RAMP_CHUNKS + 2));
    // The mute fade moves 1 dB per sample.
    assert_smooth(&chunks, 1.0 + 1e-3, "mute fade and unmute");
    assert_level(chunks.last().unwrap(), 0.0, "settled");
}

/// Muting again during an unmute fade turns around just as smoothly, and ends on time.
#[test]
fn mute_during_an_unmute_fade_turns_around_smoothly() {
    let mut rig = Rig::new(MAIN, RAMP_MS, NO_LIMIT);
    rig.set_volume(-20.0);
    rig.set_mute(true);
    rig.settle();
    rig.set_mute(false);
    let mut chunks = rig.run(4);
    rig.set_mute(true);
    let after = rig.run(2 * RAMP_CHUNKS);
    assert_eq!(silent_from(&after), Some(RAMP_CHUNKS));
    chunks.extend(after.into_iter().take(RAMP_CHUNKS));
    assert_smooth(&chunks, 1.0 + 1e-3, "unmute fade and mute");
}

// ---- Volumes below the mute level ----

/// Muting a fader set below the -100 dB the mute fades to must not make it louder.
#[test]
fn mute_below_the_mute_level_never_rises() {
    let mut rig = Rig::new(MAIN, RAMP_MS, NO_LIMIT);
    rig.set_volume(-120.0);
    rig.settle();
    rig.set_mute(true);
    let chunks = rig.run(2 * RAMP_CHUNKS);
    assert_at_most(&chunks, -120.0, "muting");
    assert_never_rises(&chunks, "muting");
    assert!(silent_from(&chunks).is_some_and(|n| n <= RAMP_CHUNKS));
}

/// Unmuting to a volume below -100 dB must not start the fade at -100 dB.
#[test]
fn unmute_below_the_mute_level_never_overshoots() {
    let mut rig = Rig::new(MAIN, RAMP_MS, NO_LIMIT);
    rig.set_mute(true);
    rig.settle();
    rig.set_volume(-120.0);
    rig.settle();
    rig.set_mute(false);
    let chunks = rig.run(2 * RAMP_CHUNKS);
    assert_at_most(&chunks, -120.0, "unmuting");
    assert_never_falls(&chunks, "unmuting");
}

/// The same, with the volume change and the unmute arriving within one chunk.
/// From the review of PR #593.
#[test]
fn unmute_below_the_mute_level_in_the_same_chunk_never_overshoots() {
    let mut rig = Rig::new(MAIN, RAMP_MS, NO_LIMIT);
    rig.set_mute(true);
    rig.settle();
    rig.set_volume(-120.0);
    rig.set_mute(false);
    let chunks = rig.run(2 * RAMP_CHUNKS);
    assert_at_most(&chunks, -120.0, "unmuting");
    assert_never_falls(&chunks, "unmuting");
}

// ---- Volume changes while playing ----

/// A new volume during a ramp turns the ramp towards it, from the level reached.
#[test]
fn volume_change_during_a_ramp_continues_smoothly() {
    let mut rig = Rig::new(MAIN, RAMP_MS, NO_LIMIT);
    rig.set_volume(-40.0);
    let mut chunks = rig.run(3);
    rig.set_volume(-10.0);
    chunks.extend(rig.run(3));
    rig.set_volume(-60.0);
    chunks.extend(rig.run(RAMP_CHUNKS + 2));
    assert_smooth(&chunks, 1.0, "ramps");
    assert_level(chunks.last().unwrap(), -60.0, "settled");
}

/// An external volume is applied by something else, for example the DAC, and the fader only
/// tracks it for a Loudness filter. The documented setup is an Aux fader without a Volume
/// filter, which has no ramp, so the Loudness filter sees the new level at once.
#[test]
fn external_volume_on_an_aux_fader_applies_at_once() {
    let params = Arc::new(ProcessingParameters::default());
    let mut faders = Faders::new(
        [UNUSED_AUX_FADER; NUM_FADERS],
        params.clone(),
        CHUNKSIZE,
        SAMPLERATE,
    );
    faders.prepare_chunk();
    // What `SetFaderExternalVolume` does.
    params.set_target_volume(AUX1, -30.0);
    params.set_current_volume(AUX1, -30.0);
    faders.prepare_chunk();
    assert_eq!(faders.levels().level_db(AUX1), -30.0);
}

// ---- Pauses ----

/// Changes made while audio is not flowing apply at once when it resumes.
#[test]
fn volume_change_while_paused_applies_at_resume() {
    let mut rig = Rig::new(MAIN, RAMP_MS, NO_LIMIT);
    rig.settle();
    rig.pause();
    rig.set_volume(-30.0);
    assert_level(&rig.chunk(), -30.0, "first chunk after resume");
}

#[test]
fn mute_while_paused_is_silent_at_resume() {
    let mut rig = Rig::new(MAIN, RAMP_MS, NO_LIMIT);
    rig.settle();
    rig.pause();
    rig.set_mute(true);
    assert_silent(&rig.run(2 * RAMP_CHUNKS), "after resume");
}

#[test]
fn unmute_while_paused_applies_at_resume() {
    let mut rig = Rig::new(MAIN, RAMP_MS, NO_LIMIT);
    rig.set_volume(-10.0);
    rig.set_mute(true);
    rig.settle();
    rig.pause();
    rig.set_mute(false);
    assert_level(&rig.chunk(), -10.0, "first chunk after resume");
}

/// A volume change while paused during a mute fade keeps the fader muted, and the fade is over
/// at resume. From the review of PR #593.
#[test]
fn volume_change_while_paused_during_a_mute_fade_is_silent_at_resume() {
    let mut rig = Rig::new(MAIN, RAMP_MS, NO_LIMIT);
    rig.set_mute(true);
    rig.run(1);
    rig.pause();
    rig.set_volume(-12.0);
    assert_silent(&rig.run(2 * RAMP_CHUNKS), "after resume");

    rig.set_mute(false);
    rig.settle();
    assert_level(&rig.chunk(), -12.0, "after unmuting");
}

/// A ramp that was running when audio stopped has nothing left to fade from when it resumes,
/// so it finishes at once, the same as a change made during the pause.
#[test]
fn ramp_running_at_a_pause_is_finished_at_resume() {
    let mut rig = Rig::new(MAIN, RAMP_MS, NO_LIMIT);
    rig.set_volume(-40.0);
    rig.run(2);
    rig.pause();
    assert_level(&rig.chunk(), -40.0, "first chunk after resume");
}

#[test]
fn mute_fade_running_at_a_pause_is_silent_at_resume() {
    let mut rig = Rig::new(MAIN, RAMP_MS, NO_LIMIT);
    rig.set_mute(true);
    rig.run(2);
    rig.pause();
    assert_silent(&rig.run(2 * RAMP_CHUNKS), "after resume");
}
