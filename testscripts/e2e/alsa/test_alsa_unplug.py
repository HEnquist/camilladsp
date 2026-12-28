"""A card that goes away while it is in use, the way an unplugged USB device does.

Unbinding the loopback card from its driver takes the same path through the kernel as
pulling out a USB device: the card is disconnected, everything that has it open gets
ENODEV, and it is not freed until all of them have closed it. Binding it again is
plugging it back in.

Only the card the test is about may be on the loopback, so the other end is snd-dummy
or the signal generator. No feeder either, since an aplay would hold the card as well.
The loopback capture then records silence, which is enough here.

This needs root, so the tests skip where sudo asks for a password. The file name sorts
last in the directory on purpose: if the card does not come back, no test comes after.
"""

import glob
import os
import subprocess
import time

import pytest

from exitcodes import EXIT_OK

from .loopback import CAPTURE, CARD, DUMMY, PLAYBACK

pytestmark = pytest.mark.alsa

DRIVER = "/sys/bus/platform/drivers/snd_aloop"

GENERATOR_CONFIG = """devices:
  samplerate: 48000
  chunksize: 1024
  capture:
    type: SignalGenerator
    channels: 2
    signal:
      type: Sine
      freq: 1000
      level: -6.0
  playback:
    type: Alsa
    channels: 2
    device: "{device}"
    format: S16_LE

pipeline: []
"""


def card_number():
    """The index of the loopback card, or None while it is gone."""
    try:
        return int(os.readlink(f"/proc/asound/{CARD}").removeprefix("card"))
    except FileNotFoundError:
        return None


def card_usable():
    """Whether the card is there, and udev has given the user access to its devices."""
    number = card_number()
    if number is None:
        return False
    nodes = glob.glob(f"/dev/snd/pcmC{number}D*") + [f"/dev/snd/controlC{number}"]
    return len(nodes) > 1 and all(os.access(node, os.R_OK | os.W_OK) for node in nodes)


class Plug:
    """Unplugs the loopback card, and plugs it back in."""

    def __init__(self):
        path = os.path.realpath(f"/sys/class/sound/card{card_number()}/device")
        self.device = os.path.basename(path)
        self._unbind = None

    def _write(self, name):
        command = f"echo {self.device} > {DRIVER}/{name}"
        return subprocess.Popen(["sudo", "-n", "sh", "-c", command])

    def unplug(self):
        """Disconnect the card. Does not wait, see `wait_until_released`."""
        self._unbind = self._write("unbind")

    def wait_until_released(self, timeout=5.0):
        """Wait for the unbind to finish, which it does when nothing has the card open."""
        assert self._unbind.wait(timeout=timeout) == 0

    def plug_in(self, timeout=5.0):
        """Bring the card back, if it was unplugged."""
        if self._unbind is None:
            return
        self.wait_until_released()
        self._unbind = None
        assert self._write("bind").wait(timeout=timeout) == 0
        deadline = time.monotonic() + timeout
        while not card_usable():
            if time.monotonic() > deadline:
                raise TimeoutError(f"the {CARD} card was not back after {timeout} s")
            time.sleep(0.02)


@pytest.fixture
def plug():
    """The Plug of the loopback card, plugged in again when the test ends.

    A test has to ask for this before `start_cdsp`. CamillaDSP is then gone when the card
    is plugged in again, also if it hangs, and it could not come back before that.
    """
    try:
        allowed = subprocess.run(["sudo", "-n", "true"], capture_output=True).returncode == 0
    except FileNotFoundError:
        allowed = False
    if not allowed:
        pytest.skip("needs sudo without a password, to unbind the loopback card")
    card = Plug()
    yield card
    card.plug_in()


def check_unplug_and_return(cdsp, plug, error):
    """Unplug the card, check that the session ends with `error`, and start it again.

    The message has to be the one from the device. That is normally ENODEV, but the kernel
    cuts off the open files a moment before it marks the PCM as disconnected, and a wait
    that wakes up in between gives EIO.
    """
    plug.unplug()
    reason = cdsp.poll_until_true("GetStopReason", lambda value: value != "None")
    assert list(reason) == [error]
    assert any(text in reason[error] for text in ("No such device", "I/O error")), reason
    cdsp.poll_until("GetState", "Inactive")
    plug.wait_until_released()

    plug.plug_in()
    cdsp.send("Reload")
    cdsp.poll_until("GetState", "Running")
    assert cdsp.send("GetStopReason") == "None"
    assert cdsp.exit() == EXIT_OK


def test_unplugged_capture(plug, start_cdsp, alsa_config):
    """The capture notices through its control events, before it even reads.

    An error from those used to be unwrapped, which took the whole process down.
    """
    config = alsa_config(capture_device=CAPTURE, playback_device=DUMMY)
    cdsp = start_cdsp(config=config, extra_args=["--wait"])
    check_unplug_and_return(cdsp, plug, "CaptureError")


def test_unplugged_playback(plug, start_cdsp, tmp_path):
    """The playback fails on a write, and has to give up on the data it still holds.

    The threaded backend used to try the same data again forever, so the engine never got
    to stop and the card was never released.
    """
    config = tmp_path / "unplug.yml"
    config.write_text(GENERATOR_CONFIG.format(device=PLAYBACK))
    cdsp = start_cdsp(config=str(config), extra_args=["--wait"])
    check_unplug_and_return(cdsp, plug, "PlaybackError")
