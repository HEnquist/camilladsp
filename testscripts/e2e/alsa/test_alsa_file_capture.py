"""A file capture played on ALSA through a start, a restart and the end of the stream.

A file capture has no clock of its own. It reads as fast as the pipeline takes the data,
so it runs ahead of the playback and keeps the channel to it full. After every start
or restart the playback level is then above the target by the whole channel. With a
capture that has a clock, that would be a backlog that arrived late, and the backend
drops it to get back to the target. Here it is just the stream, which was never late,
and dropping it would cut out a piece of the file.

The input is a counter, one value per frame, which the 32 bit loopback carries exactly.
Silence may be inserted at a start or after an underrun, but every value has to come
out once and in order. A dropped chunk shows up as a jump in the counter.

The restart is made the same way as in test_alsa_gap.py, by stopping the process for
a moment so that the playback underruns.
"""

import os
import signal
import subprocess
import time

import numpy as np
import pytest

from exitcodes import EXIT_OK

from .loopback import (
    ALSA_FORMAT, PLAYBACK, PLAYBACK_CABLE, RECORD, STALL_CARD, STALL_PLAYBACK, STALL_RECORD,
    DummyClock, decode, encode, pcm_state, stall_card_present, wait_for_pcm_state,
)

pytestmark = pytest.mark.alsa

RATE = 48000
FMT = "S32_LE"
CHUNKSIZE = 1024
PERIOD = CHUNKSIZE // 2  # The playback period for this chunk size, see DummyClock.
# Three seconds, in whole chunks so that the last one is not padded.
FRAMES = 140 * CHUNKSIZE
# Longer than the target level plus a chunk, so the playback underruns.
GAP = 0.12
RECORD_SECONDS = 7


def write_counter(path, trailing_silence=0, frames=FRAMES):
    """Write a stereo counter and return its nonzero values."""
    values = np.arange(1, frames + 1, dtype=np.int64)
    path.write_bytes(encode(FMT, np.repeat(np.pad(values, (0, trailing_silence)), 2)))
    return values


def config(tmp_path, filename, playback, chunksize=CHUNKSIZE):
    path = tmp_path / "filecapture.yml"
    path.write_text(
        "\n".join(
            [
                "devices:",
                f"  samplerate: {RATE}",
                f"  chunksize: {chunksize}",
                "  capture:",
                "    type: RawFile",
                "    channels: 2",
                f"    filename: {filename}",
                f"    format: {FMT}",
                "  playback:",
                "    type: Alsa",
                "    channels: 2",
                f'    device: "{playback}"',
                f"    format: {FMT}",
                "",
                "pipeline: []",
                "",
            ]
        )
    )
    return str(path)


def start_recorder(frames, path, device):
    """Start recording the playback cable to `path`, before CamillaDSP opens the other end.

    It records to a file rather than a pipe, since nothing reads a pipe until the end,
    and arecord would block on it as soon as it was full and miss the run.
    """
    return subprocess.Popen(
        [
            "arecord", "-q", "-D", device, "-t", "raw", f"--period-size={PERIOD}",
            "-f", ALSA_FORMAT[FMT], "-r", str(RATE), "-c", "2",
            "-s", str(frames), str(path),
        ],
        stderr=subprocess.PIPE,
    )


def play_counter(start_cdsp, tmp_path, playback, record, restart=False):
    # The system-timer loopback can clear part of its final capture transfer on drain.
    # Let the restart test drain on silence. The EOF test ends on the last counter value.
    values = write_counter(tmp_path / "counter.raw", CHUNKSIZE if restart else 0)
    recording = tmp_path / "recorded.raw"
    recorder = start_recorder(RECORD_SECONDS * RATE, recording, record)
    try:
        # Give arecord the time to open the cable and lock its format.
        time.sleep(0.5)
        cdsp = start_cdsp(
            config=config(tmp_path, tmp_path / "counter.raw", playback),
            extra_args=["--wait"],
            wait_for_running=False,
        )
        if restart:
            time.sleep(1.0)
            os.kill(cdsp.pid, signal.SIGSTOP)
            try:
                time.sleep(GAP)
            finally:
                # A process left stopped would hang the teardown.
                os.kill(cdsp.pid, signal.SIGCONT)
        assert cdsp.poll_until_true("GetStopReason", lambda reason: reason != "None") == "Done"
        _, errors = recorder.communicate(timeout=RECORD_SECONDS + 10)
    finally:
        if recorder.poll() is None:
            recorder.kill()
            recorder.wait()
    assert recorder.returncode == 0, errors.decode().strip()

    frames = decode(FMT, recording.read_bytes())
    assert np.array_equal(frames[:, 0], frames[:, 1]), "the channels differ"
    return values, frames[:, 0]


@pytest.mark.parametrize("playback", [STALL_PLAYBACK, "test_dshare"], ids=["hw", "dshare"])
def test_all_frames_are_played_at_end_of_stream(start_cdsp, tmp_path, monkeypatch, playback):
    # The Dummy clock advances one whole period at a time, and the file ends on a period.
    if not stall_card_present():
        pytest.skip("needs the loopback card clocked by snd-dummy")
    if playback == "test_dshare":
        asound = tmp_path / "asound.conf"
        asound.write_text(
            "<confdir:alsa.conf>\n"
            "pcm.test_dshare {\n"
            "  type dshare\n"
            f"  ipc_key {os.getpid()}\n"
            f'  slave {{ pcm "{STALL_PLAYBACK}" rate {RATE} format {FMT} '
            f"period_size {PERIOD} buffer_size {4 * CHUNKSIZE} }}\n"
            "  bindings { 0 0 1 1 }\n}\n"
        )
        monkeypatch.setenv("ALSA_CONFIG_PATH", str(asound))
    clock = DummyClock(PERIOD)
    try:
        values, frames = play_counter(start_cdsp, tmp_path, playback, STALL_RECORD)
    finally:
        clock.stop()
    np.testing.assert_array_equal(frames[frames != 0], values)


def test_drain_finishes_on_a_slow_playback_clock(start_cdsp, tmp_path):
    if not stall_card_present():
        pytest.skip("needs the loopback card clocked by snd-dummy")
    chunksize = 4096
    period = chunksize // 2
    source = tmp_path / "counter.raw"
    write_counter(source, frames=8 * chunksize)
    clock = DummyClock(period)
    try:
        cdsp = start_cdsp(
            config=config(tmp_path, source, STALL_PLAYBACK, chunksize),
            extra_args=["--wait"],
            wait_for_running=False,
        )
        wait_for_pcm_state(0, "p", 0, "DRAINING", card=STALL_CARD)
        # Each pause fits within the 0.54 s drain timeout. Together they exceed it.
        for _ in range(2):
            clock.stop()
            time.sleep(0.35)
            assert pcm_state(0, "p", 0, STALL_CARD) == "DRAINING"
            clock = DummyClock(period)
            time.sleep(1.5 * period / RATE)
        reason = cdsp.poll_until_true("GetStopReason", lambda reason: reason != "None")
    finally:
        clock.stop()
    assert reason == "Done"


@pytest.mark.parametrize("command", ["Stop", "Exit"])
def test_a_command_interrupts_a_drain(start_cdsp, tmp_path, command):
    chunksize = 32768
    source = tmp_path / "counter.raw"
    write_counter(source, frames=8 * chunksize)
    cdsp = start_cdsp(
        config=config(tmp_path, source, PLAYBACK, chunksize),
        extra_args=["--wait"],
        wait_for_running=False,
    )
    wait_for_pcm_state(0, "p", PLAYBACK_CABLE, "DRAINING", timeout=10)
    # There are about 2.7 seconds left in the full device buffer.
    if command == "Exit":
        assert cdsp.exit(timeout=1.5) == EXIT_OK
    else:
        cdsp.send(command)
        wait_for_pcm_state(0, "p", PLAYBACK_CABLE, "closed", timeout=1.5)


def test_no_frames_are_lost_at_a_start_or_a_restart(start_cdsp, tmp_path):
    """Check the gap made a hole so the test cannot pass without a restart."""
    values, frames = play_counter(start_cdsp, tmp_path, PLAYBACK, RECORD, restart=True)
    signal_frames = np.flatnonzero(frames)
    out = frames[signal_frames]
    assert len(out) > 0 and out[0] == 1, "the stream does not start with the first frame"
    # The loopback goes on playing what is left in its buffer for a moment after the
    # underrun, so a short run of old values comes out again before the silence. Those
    # are repeats, never new values, so the highest value so far has to grow one at a
    # time. A dropped chunk makes it jump.
    highest = np.maximum.accumulate(out)
    jumps = np.flatnonzero(np.diff(highest) > 1)
    assert len(jumps) == 0, (
        f"frames were dropped, the counter jumps at "
        f"{[(int(highest[i]), int(highest[i + 1])) for i in jumps[:5]]}"
    )
    assert highest[-1] == len(values), f"only {highest[-1]} of {len(values)} frames came out"
    holes = np.flatnonzero((np.diff(signal_frames) > 1) & (highest[:-1] < len(values)))
    assert len(holes) > 0, "the playback did not restart during the gap"
