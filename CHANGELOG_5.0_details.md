# CamillaDSP 5.0.0, detailed changes
This is the full list of changes in 5.0.0, with background and measurements.
See [CHANGELOG.md](CHANGELOG.md) for the short version.

## New features
- Websocket commands for streaming signal level and state change events.
- Websocket commands for audio spectrum data (single read & streaming).
- Websocket command for getting device capabilities.
- The websocket messages are published as JSON Schema in `docs/websocket_schema.json`, generated
  from the protocol types like `docs/websocket.md`. Clients can validate the commands they send and
  the replies they handle against it. Fields that are not in the schema fail validation.
- New `Slip` resampler for very cheap rate adjust between independent clocks at the same nominal rate.
- RF64 support for reading and writing wav files larger than 4 GB (`use_rf64` for File playback).
- New `LookaheadLimiter`, as a single-channel filter and as a multichannel processor with
  configurable monitor and process channels.
- ASIO: capture and playback can now use two different ASIO devices. Previously both sides had to
  use the same one.
- The corner frequency and Q of the two `Loudness` shelves can be set with the new `high_freq`,
  `low_freq`, `high_q` and `low_q` parameters. They were previously fixed.
- PipeWire capture has a new `loopback` parameter for capturing from the output of a sink instead
  of from a source, matching the `loopback` parameter of the WASAPI backend. This is also what
  makes `autoconnect_to` accept the name of a sink, since WirePlumber only considers sources when
  it resolves a capture target by name.
- PipeWire capture and playback now request their sample rate as the graph rate via `node.rate`.
  A multi-rate DAC can then run at the rate of the active config, if PipeWire is configured to
  allow it with `default.clock.allowed-rates`. With the default settings nothing changes.

## Changes
- Checking a config no longer stops at the first problem. Every problem is listed, one per line,
  each starting with where it is in the config, like `filters.lp.parameters.freq`. A YAML error
  still stops the parsing, so only that one is listed.
- A config for a device type this build does not have, such as `Wasapi` on Linux, is reported as
  not supported, and the rest of the config is still checked. It used to stop at an unknown variant
  error.
- `Volume` filters in the pipeline that use the same fader must now have the same `ramp_time_ms`
  and `limit`, since these now belong to the fader. A `Loudness` filter on an Aux fader without a
  `Volume` filter now also follows `SetFaderVolume`, not only `SetFaderExternalVolume`.
- The ASIO backend no longer uses the ASIO SDK from Steinberg. It talks to the ASIO drivers
  directly through the COM interfaces they expose, using the `azo` crate. Windows builds with ASIO
  are therefore no longer restricted to GPLv3, and the usual dual license applies to every build.
  Building no longer requires the SDK, LLVM/Clang or `bindgen`.
- ASIO: the ASIO4ALL driver is refused with an error pointing to the Wasapi backend. It tolerates
  only one instance per process, which crashed CamillaDSP when a configuration was reloaded after a
  failed one. It only makes an ordinary Windows device reachable over ASIO, which the Wasapi backend
  already does, in exclusive mode with one emulation layer less.
- ASIO support is now always included in Windows builds, and the separate
  `camilladsp-windows-asio-amd64.zip` download is gone. The regular Windows binary now includes
  ASIO, and still runs on systems without any ASIO drivers installed, where it simply reports no
  available ASIO devices.
- Much faster biquad filtering. A biquad waits on its own feedback path, leaving the processor
  idle, so several independent ones are now run at once: several channels side by side, and
  several positions of a channel's cascade skewed against each other. A run of biquads in a
  filter step is compiled into one cascade per channel, so the same trick reaches across the
  filters inside the step. Measured per chunk at a chunksize of 1024: a pipeline of 16 biquads
  on four channels followed by 16 more on two went from 249 to 39 us, sixteen channels of three
  biquads went from 128 to 28 us, and a mixed pipeline of biquads and FIR filters went from 707
  to 481 us. Results are bit-identical to running the filters one at a time.
  Adjacent biquad filter steps on the same channels are now merged, so biquads configured as
  separate steps also benefit from running as one cascade.
- Biquad filters are no longer sent to the thread pool when `multithreaded` is enabled, since
  running them several at a time already keeps the processor busy. The same biquad pipeline
  measured 39 us on the main thread against 222 us on the thread pool.
- Biquads now use fused multiply-add on hardware that has it, about 18% faster on aarch64. The
  fused form rounds once instead of twice, so results can differ from 4.1.3 in the last few bits.
- The `DiffEq` filter is now a direct form 2 transposed structure, the same form the biquads use,
  instead of two ring buffers addressed with modulo. Orders up to eight keep their state in
  registers for a whole chunk. About 1.4 times faster at second order and 3.4 times at eighth
  order. The new form rounds differently, so results can differ from 4.1.3 in the last few bits.
- Faster convolution setup and processing, and lower memory use. Convolution filters
  share one FFT planner instead of each building and discarding its own, channels that use
  the same filter share one copy of its transformed coefficients instead of each keeping a copy,
  and the segmented spectra are held in one contiguous allocation rather than one block per
  segment. Reloading eight 16384 tap filters at a chunksize of 16384 went from about 3.0 ms to
  about 0.9 ms, and a four channel pipeline with a one million tap filter went from 5.1 ms to
  3.8 ms per chunk with `multithreaded` enabled, using a quarter of the coefficient memory. The
  setup saving grows with `chunksize` and applies even when every channel uses a different impulse
  response. The coefficient sharing requires the channels to refer to the same named filter, and
  helps most with `multithreaded` enabled, where the copies would otherwise compete for memory
  bandwidth at the same moment. Without it the gain is smaller, and limited to filters large
  enough to crowd the cache but small enough that a single copy still fits.
  Coefficient preparation now reuses one padding buffer for all segments. Processing reuses
  the FFT input buffer for the output and shares scratch storage between the forward and inverse
  transforms. The output buffer saving is 16 KiB per channel at a chunksize of 1024 in f64,
  or 8 KiB in f32. The input spectra are visited in two contiguous spans, avoiding a modulo
  calculation for every segment.
- Delay filters exchange whole slices with their history buffer instead of pushing and popping
  individual samples through a ring buffer.
- Lookahead limiters reuse release calculations and read contiguous portions of their history,
  reducing the work both during gain reduction and while the signal stays below the limit.
- Compressors reuse a constant gain for blocks below the threshold, and noise gates skip gain
  application while fully open. Gain and Volume filters skip multiplication by unity.
- Dithering chooses the shaped or unshaped loop once per chunk. Flat triangular dither uses the
  difference of two uniform samples, and noise shaping uses contiguous history storage.
- RMS, peak and capture level scans use independent accumulators that the compiler can vectorize.
  Capture and playback level notifications use counters without unused mutexes or wakeups.
- The NEON and AVX convolution kernels fold the accumulation into their fused multiply-adds,
  instead of adding each product to the sum separately. About 5% faster with long filters on
  aarch64. Results can differ from 4.1.3 in the last few bits.
- Config validation already reads and checks every coefficient file, so what it read is now kept
  and reused when the config is applied, rather than being thrown away and read a second time.
  Applying a config with large FIR filters no longer reads or transforms anything on the processing
  thread, so it no longer stalls the audio. Not reading the files twice also removes the chance of
  the second read failing on a file that has moved since.
- Configuration values and filter coefficient math are now always 64-bit, independent of the
  processing precision. An f32 build therefore parses configs, serialises them over the websocket,
  and computes filter coefficients exactly like a normal build, and rounds only once when the
  finished coefficients enter the processing path. This noticeably improves f32 accuracy for
  low-frequency biquads.
- The audio buffers used for spectrum analysis are now only filled after a client has asked for
  spectrum data, and only on the side that was asked for.
  They were previously written on every chunk, on both the capture and playback threads,
  whether or not anything was reading them.
  Setups that never use the spectrum no longer pay for it,
  and a client that only looks at one side does not pay for the other.
  The first spectrum request for a side can report insufficient data until enough audio has
  accumulated, typically well under a tenth of a second.
- Spectrum analysis is done in 32-bit float, which halves the memory used by its audio buffer.
  The numerical noise floor stays far below the displayed range.
  History writes and reads now work on contiguous slices, including reads averaged over channels.
- CoreAudio and WASAPI playback copy the audio data as whole slices instead of one byte at a time,
  which lowers the CPU load of the real-time playback thread.
- The module names in log messages start with `camilladsp::` instead of `camillalib::`, following
  the library rename, so a `custom_log_spec` filter like `camillalib::filters=debug` must be
  changed to `camilladsp::filters=debug`.
- The pre-built Linux binaries now need glibc 2.34 or newer, meaning Raspberry Pi OS Bookworm
  or another distribution of similar age. Older systems must build from source.
- No more pre-built armv6 binary for the Raspberry Pi 1 and the original Pi Zero.
  Those must build from source.
- Threaded Alsa and PipeWire capture now wait when the queue to the processing thread is full,
  instead of dropping the chunk. Every other backend already waited, and `queuelimit` is meant to
  bound the latency. Under overload the loss now happens at the device, which logs it.
- All backends handle a playback ring buffer that stays full the same way. They wait for the
  device to make room for up to eight chunk durations, then drop the whole chunk. CoreAudio, ASIO
  and PipeWire previously pushed as much of the chunk as fitted, and every backend except threaded
  Alsa gave up after half the time.
- Overruns and underruns are logged the same way in every backend. A warning is printed once when
  one starts, recovery from a playback underrun is logged at info, and the details of each event
  are logged at trace. Some backends previously warned on every chunk or callback, flooding the
  log, while others only logged at debug level.
- Rate adjust that steers a device clock (Alsa Loopback, UAC2 gadget, BlackHole) uses a new
  dead-beat controller, which calculates the matching speed from the change of the average level
  between intervals. After a 200 ppm step on the Alsa Loopback it was back within 10 frames of the
  target in 16 s, where the PI controller needed about 100 s. Async resamplers still use PI.
- Rate adjust refers each buffer level to when its chunk was captured, so that a late chunk no
  longer reads as a low level. This makes the level readings considerably less noisy.
  The Alsa backends take the capture time from the device position.
- Rate adjust takes the median of the last five buffer levels. That drops a single chunk that
  arrives very late, and the reading a chunk too low that can follow it before the device side has
  counted the chunk pushed just before. Such pairs were seen with BlackHole, where a pitch change
  can block the capture thread for up to 50 ms.
- The default `adjust_interval_s` is 2 s instead of 10 s. The PI controller reacts over a time
  proportional to the interval, so it is now about five times faster, while its corrections stay
  smooth. The dead-beat controller is tuned for intervals of about this length.
- Alsa: the playback buffer level is only published when rate adjust is enabled, like in the
  other backends.
- CoreAudio: the capture, processing, filter worker and playback threads join the audio workgroup
  of the playback device, or of the capture device when playback is not CoreAudio.
  The workgroup tells the scheduler that the threads work against the deadline of the device's IO
  thread, which keeps them on the performance cores of Apple silicon.
  In one report the processing load went from 8.4 % to 1.4 % on an M1 Pro.
  Workgroups need macOS 11 or later. The functions are looked up at runtime, so the Intel build
  still runs on older versions, with the threads left out of the workgroup as before.
- CoreAudio: the IO buffer size of the devices was never set, and the backend assumed 512 frames.
  That put a floor of a few 512-frame buffers on the latency, whatever the `chunksize`.
  The backend now asks for buffers of `chunksize` frames, clamped to the range the device supports,
  but only when that is smaller than the size the device already uses.
  The size the device ends up using is logged at info level. When the device can't go as low as
  the chunk size, the log message suggests the `chunksize` that matches the device buffer.

## Bugfixes

### Config validation
- `samplerate`, `capture_samplerate`, `chunksize`, the device `channels`, the mixer channel counts
  and the dummy convolution `length` must now be larger than zero. Previously `samplerate: 0`
  reached the coefficient math, `capture_samplerate: 0` made the process hang or panic once the
  resampler was built, and `chunksize: 0` hung on startup without producing any audio. A
  samplerate override that would scale a small `chunksize` down to zero now keeps one frame
  instead.
- The free `AsyncSinc` resampler parameters are now validated. `sinc_len` must be larger than zero,
  `oversampling_factor` must be large enough for the chosen interpolation, and `f_cutoff` must be
  larger than 0 and no larger than 1.0. These previously panicked inside the resampler on the first
  chunk, rather than being reported when the config was loaded.
- `rate_measure_interval_s` must now be larger than zero, matching `adjust_interval_s`.
- `queuelimit` must now be at least 1. A value of 0 made each queue between the threads hand over
  one chunk at a time, with no slack between them. The new queues always hold at least one chunk,
  so 0 would otherwise silently have become 1.
- A mixer mapping that lists the same source channel twice is now rejected. The check existed but
  never fired, so the channel was simply mixed in twice.
- Mixer source gains now have the same range as the `Gain` filter, -150 to +150 dB, or -10 to +10
  when linear. They had no limit before.
- The `limit` of a `Volume` filter must be in the range -150 to +50 dB, like `volume_limit`.
- A negative `attenuation` for the `NoiseGate` is rejected. The gate applied it as a boost of the
  quiet parts, of up to 100 dB.
- Device names and file names in the devices section must not be empty. An empty one used to pass
  the check and only failed when the device was opened.
- A `RawFile` capture from a FIFO that has no writer yet no longer hangs the config validation.
  The check opened the FIFO, which blocks until a writer appears, so CamillaDSP never started.
  A FIFO is now only checked for existence.
- A directory is no longer accepted as the `RawFile` capture file. Opening it succeeded,
  so the error only came when the capture started reading.
- The `Compressor` now rejects a `factor` of zero, which previously gave every sample above the
  threshold an infinite gain. Values below 1.0 are still allowed, for upward expansion.
- No numeric config value accepts `.nan`, `.inf` or `-.inf` any more. The range tests were written
  so that every comparison against NaN passed, and one-sided tests let infinities through.
- A convolution filter with an empty inline `values` list is now rejected by the config
  validation, instead of being accepted and then panicking on the first chunk.
- The `DiffEq` filter now rejects unstable coefficients. The `a` coefficients are checked with the
  Schur-Cohn stability test when the config is loaded, and a filter with poles on or outside the
  unit circle is no longer accepted and then allowed to run away to full scale.

### Config updates
- A new config that only changes `description` fields no longer rebuilds anything.
  A changed pipeline step or mixer description used to rebuild the whole pipeline,
  and a filter or processor description rebuilt that filter or processor,
  which for a `Conv` filter meant reading the coefficient file again.
  The new descriptions are still stored and returned by `GetConfig`.
- The websocket `Reload` command returned `ConfigValidationError` for a config file that could not
  be read or parsed, and `ConfigReadError` for one that failed validation. They are now the right
  way round, matching `SetConfig` and the other config commands.
- The error from `SetConfigValue` for a JSON Pointer that is not in the config names the pointer,
  instead of a literal `'{}'`.

### DSP
- RACE clears subnormal feedback and delay state after each chunk, so an impulse that decays
  to silence no longer leaves it spending CPU time on inaudibly small values.
- Growing a recycled channel container now reserves the requested capacity. Since 4.0, it
  subtracted the old capacity even though `reserve_exact` counts from the empty container's
  length, allowing allocation while processing a chunk.
- The `DiffEq` filter now scales its coefficients so that a0 becomes unity. The first `a`
  coefficient was previously ignored, so any value other than 1.0 gave a filter with the wrong
  gain compared to the documented transfer function.
- Changing the parameters of a `Biquad` filter on the fly no longer produces a large transient.
  The filter state is kept as before, but is now scaled down when the new coefficients would ring
  louder from it than the old ones would have. A pole near DC amplifies inherited state by a factor
  of several hundred, so swapping a peaking EQ for a 25 Hz highpass while audio was playing
  previously peaked at sixteen times full scale.
- Changing the volume or the limit of a muted fader no longer restarts the volume ramp.
  On a settled mute, the restarted ramp went from -100 dB to -100 dB, so the signal came through
  at -100 dB for one ramp time instead of being silent.
  During a mute ramp, the restart made silence come up to one ramp time late.
  The new volume is now stored and used after unmuting, and a mute ramp ends on time.
- A lowered volume limit now applies from the next chunk also in the middle of a ramp.
  A ramp heading below the new limit used to carry on from where it would have been without the
  limit, and stayed above the limit until it caught up.
  A ramp now steps from the level reached, and still ends when it was going to.
- Muting a fader set below -100 dB no longer raises the level towards -100 dB before it goes
  silent, and unmuting to such a volume no longer starts the ramp at -100 dB.
- Processors before the first mixer no longer lose the channels they read when the mixer does not
  use them. Those channels were not captured, which made the `Compressor` and `NoiseGate` panic,
  the multichannel `LookaheadLimiter` react to stale peaks, and `RACE` skip its processing.
- The clipped samples counter no longer loses counts. The clipped samples of a chunk were dropped
  whenever the playback status was busy, for example while a websocket client read it, so the
  counter read low on a loaded machine, which is when clipping is most likely.

### Rate adjust
- Rate adjust ignores the playback buffer level when the device has not updated it for more than
  twice the usual time, and at least two chunks. This happens when a device stops taking data,
  and the level then decays to zero, which wound up rate adjust. After that, and after a pause, a
  new adjust period starts. Before, the first level after a pause went into an adjust period that
  had expired long ago, together with the levels from before the pause.
- `stop_on_rate_change` could stop processing on its own with a short `rate_measure_interval_s`.
  Data arrives a chunk at a time, so each measurement is off by up to a chunk, about 10 % for
  0.2 s windows with 1024-frame chunks at 48 kHz. That noise alternates in sign, but measurements
  outside the limit in either direction counted as in a row. Now only measurements off in the same
  direction count. It also stopped after four measurements instead of the documented three.

### Audio threads
- Waiting for audio data between the capture, processing and playback threads no longer yields
  the CPU. The crossbeam channels used before spin and then call `yield_now()` up to four times
  before they block, and on macOS a single yield from a real-time thread can take several
  milliseconds when other threads are busy. With 32-frame chunks at 96 kHz on a loaded machine,
  this gave occasional delays of up to 10 ms between the threads, which is enough to underrun the
  playback device at small chunk sizes. Waiting now blocks right away, and the worst delay in the
  same test was below 0.4 ms. The channels are still crossbeam channels, wrapped so that a blocked
  thread is woken by a condition variable instead.
- At the end of a stream, for example when a file capture reaches the end of the file, the
  playback device was stopped as soon as it had been given the last chunk.
  What was still queued for the device and in the device buffer was lost, typically the last few
  chunks of the stream.
  Playback now waits for the device to play everything before it reports that it is done.
  The wait follows the device clock, so a device that runs slow still gets to finish,
  and it is given up if the device stops playing. A `Stop` or `Exit` command ends it right away.
  This applies to the Alsa, CoreAudio, PipeWire, Wasapi and ASIO backends.
  On Alsa, the drain call returned at once since the playback device is opened in non-blocking
  mode. On PipeWire, the stream is now drained with PipeWire's own drain call.

### Exit codes
- Without `--wait`, CamillaDSP exits once the processing session ends, whatever ended it.
  A device error or a sample rate change went the same way as a normal end of stream,
  and the process exited with code 0. The stop reason is lost with the process,
  so a supervisor could not tell a failed session from one that finished.
  A session that stops on an error now gives exit code 102, as the readme says.

### Alsa
- A stream that ended while the playback device was stalled was reported as finished normally,
  with stop reason `Done`, although what was left in the device buffer was never played.
  It is now a playback error. This applies to both Alsa backends.
- After a capture overrun, the capture device is now started right after it is prepared.
  It was previously left prepared until a poll timed out, so capture delivered nothing in between.
  On a USB device using implicit feedback, capture and playback share an endpoint,
  and the delayed start could then fail with EPIPE, which stopped processing.
- Playback that resumed after the device stalled, for example a UAC2 gadget whose host closed and
  reopened the stream, started with the zeros written while stalled still in the device buffer.
  The level then started near the full buffer size, and rate adjust slowly drained it towards an
  underrun. The device is now restarted on resume, and starts at the target level.
- Restarting playback after an underrun waited the whole target delay on top of the time spent
  preparing the device and the chunks already queued, so it started above the target level.
  Both are now subtracted from the wait.
- After a gap in the data, for example while CamillaDSP got no CPU time, playback underran and
  was restarted at the target level. The data that had been held up in the capture device during
  the gap then arrived on top of that. The level ended up thousands of frames above the target,
  and rate adjust took 30 s or more to bring it back. Right after a restart, chunks are now
  dropped while the level is more than a chunk or two above the target.
  This applies to both the default and the threaded backend.
  It is not done with the file, stdin and signal generator capture devices, which have no clock
  of their own and run ahead of the playback, so nothing they deliver is ever late.
- Several Alsa calls that can fail, for example when a USB device is unplugged, caused a panic.
  A capture device that disappears is now reported as a capture error.
  If the controls of a card can't be opened, a warning is logged and audio runs without them,
  which means no linked volume and mute, no pitch control, and no stop when the source is inactive.
  An error for a single control event is also only logged.
  This applies to both the default and the threaded backend.

### Alsa, threaded backend
These apply to the optional `threaded-alsa` build feature.
- Rate adjust no longer corrects twice when the device has a pitch control. Capture from a
  Loopback or UAC2 gadget with an async resampler adjusted both the pitch control and the
  resampler, and playback to a UAC2 gadget adjusted both the gadget pitch and the capture speed.
  Like the default Alsa backend, it now uses the pitch control when there is one, and otherwise
  the resampler or the capture speed.
- A capture read that returned nothing after recovering from an overrun was handled as a stall,
  which paused playback. Capture now just reads again.
- While the playback device was stalled, the estimated buffer level decayed to zero, and rate
  adjust wound up to its limit. Chunks also kept queueing for the stalled device, holding up
  capture and processing, and were all played after it resumed, many times the target level.
  Rate adjust now ignores the level while stalled. Chunks are dropped while stalled, like in the
  default backend.
- A stalled capture did not show as `Stalled` in the processing state, and after it resumed the
  first buffer level sample was zero, which sent rate adjust to its limit. Playback also resumed
  with only the silence that was left in the device, often a chunk or more below the target
  level. It is now topped up to the target.
- Restarting playback after an underrun primed the device to the target level counting the chunk
  about to be written. The level is measured just before a chunk is written, so it then read a
  chunk below the target.
- Stopping CamillaDSP while the playback device was stalled hung, since the playback thread kept
  waiting to write to the stalled device.
- When the playback device failed, for example because it was unplugged, the playback thread kept
  trying to write the same data. The session never ended, and the log filled up quickly.
  The thread now stops. This also applies when it fails while there is only silence to play,
  which was not reported at all.
- On a pause, the playback device was paused, and then unpaused right away to write silence while
  waiting for data. The pause was still recorded, so further pauses were ignored and the device
  was not drained at the end of the stream. The device now keeps running on silence during a
  pause, like in the WASAPI, CoreAudio, ASIO and PipeWire backends.
- The playback thread busy-waited for data, which kept one CPU core fully loaded at real time
  priority. That starves everything else scheduled on that core. It now blocks until data
  arrives, or until the device is about to run low.

### ASIO
- Size the ring buffer and prefill from the driver's actual buffer size instead of just
  `chunksize`, fixing continuous underruns when the driver requests a larger buffer than `chunksize`.
- When capture timed out waiting for the driver, the part of the chunk that had not arrived was
  filled with leftover audio from the previous chunk. It is now filled with silence.
- Starting playback, and restarting it after an underrun, added the target level of silence, or
  a whole driver buffer if that is larger, on top of the data already queued, so playback started
  above the target level. The silence now only fills up to that level.
- After a gap in the data, the backlog that arrives after the restart is dropped, like in the Alsa
  backends. This is not done with the file, stdin and signal generator capture devices.

### CoreAudio
- Starting playback, and restarting it after an underrun, added the target level of silence on top
  of the data already queued, so playback started above the target level.
  The silence now only fills up to the target.
- After a gap in the data, the backlog that arrives after the restart is dropped, like in the Alsa
  backends. This is not done with the file, stdin and signal generator capture devices.

### WASAPI
- Starting playback, and restarting it after an underrun, added the target level of silence on top
  of the data already queued, so playback started above the target level.
  The silence now only fills up to the target.
- After a gap in the data, the backlog that arrives after the restart is dropped, like in the Alsa
  backends. This is not done with the file, stdin and signal generator capture devices.
- The playback buffer level could jump by one device period, 10 ms in shared mode, and stay there
  for seconds. Rate adjust then corrected for drift that was not there.
  With VB-Audio Virtual Cable, the engine's read of a period is sometimes not yet visible
  when the playback thread wakes up for it. The data waiting in front of the device then looks a
  period larger, until a later wakeup sees two periods taken at once.
  Such a late read is now recognised and left out of the level.
- A stalled capture did not show as `Stalled` in the processing state.
- Exclusive mode no longer asks the driver about 24-bit formats in the WAVEFORMATEX form, which
  cannot tell packed 24-bit samples from padded ones. A driver could accept the format there and
  then treat the samples as the other layout.

### PipeWire
- An `autoconnect_to` target that cannot be found now leaves the node unconnected, instead of
  falling back to the default device and capturing from or playing to the wrong node. The node is
  connected automatically if the target appears later.
- Losing the connection to the processing thread is now reported as a playback error rather than
  as a normal end of playback, like the other backends do.
- Starting playback, and restarting it after an underrun, began on whatever was queued, so with a
  target level above a chunk it started below the target. Silence is now played first to fill up
  to the target, like in the other backends.
- After a gap in the data, the backlog that arrives after the restart is dropped, like in the Alsa
  backends. This is not done with the file, stdin and signal generator capture devices.

### File
- File playback now writes correct wav header sizes, and stops at the 4 GB limit for plain wav.
- File capture now stops on a read error. It previously reported the error but kept going, passing
  on the data of the previous read as if it were new.

## Config changes (breaking)
- The `FivePointPeq` biquad combo is extended to a free number of bands, and is renamed
  `NPointPeq`. The fifteen numbered parameters are replaced by a `bands` list of at least two
  entries, each with `freq`, `gain` and `q`. The first band is a low shelf, the last a high shelf,
  and the ones in between peaking filters, so an old five band equalizer becomes a list of five
  bands in the order it already used, `fls`/`gls`/`qls` first and `fhs`/`ghs`/`qhs` last. Two new
  rules come with it: the bands must be listed with rising frequency, and a band with a gain
  smaller than 0.001 dB is left out when the filter is built, which is how a band is disabled
  without removing it.
- Time values no longer accept unitless numbers. Every time-valued parameter now states its unit.
- Tunable times take a mandatory companion unit field:
  - `Delay` filter: `unit` renamed to `delay_unit` (now required).
  - `RACE` processor: `delay_unit` now required.
  - `Compressor` and `NoiseGate` processors: added required `attack_unit` and `release_unit`.
    The previous `attack`/`release` values were in seconds, so add `attack_unit: s` and `release_unit: s`
    to keep the old behavior.
  - `LookaheadLimiter` filter: the shared `unit` is split into `attack_unit` and `release_unit`.
- Fixed-unit times bake the unit into the field name:
  - `adjust_period` renamed to `adjust_interval_s` (also aligns wording with `rate_measure_interval_s`).
  - `silence_timeout` renamed to `silence_timeout_s`.
  - `rate_measure_interval` renamed to `rate_measure_interval_s`.
  - `volume_ramp_time` renamed to `volume_ramp_time_ms`.
  - `Volume` filter: `ramp_time` renamed to `ramp_time_ms`.
- Delay and RACE now also accept `s` (seconds) as a unit.
- The `Limiter` filter is renamed to `Clipper` (`type: Limiter` becomes `type: Clipper`), to avoid
  confusion with the new `LookaheadLimiter`. Its parameters are unchanged.
- Stricter validation, so some configs that loaded in 4.x are now rejected.
  See [Config validation](#config-validation) under bugfixes for the full list.

## Websocket protocol changes (breaking)
- Messages are now internally tagged with a uniform object shape.
  - Commands carry the name in a `command` field, with arguments in named fields:
    `"GetVersion"` becomes `{"command": "GetVersion"}`, and `{"SetUpdateInterval": 500}` becomes
    `{"command": "SetUpdateInterval", "value": 500}`.
  - Replies carry the name in a `reply` field as a single flat object:
    `{"GetUpdateInterval": {"result": "Ok", "value": 500}}` becomes
    `{"reply": "GetUpdateInterval", "result": "Ok", "value": 500}`.
  - Errors are flat too: `result` holds the error name, and any description rides at the top level
    in a `message` field, replacing the previous double-nested shape.
  - Commands that took multiple arguments now use named fields instead of an array, for example
    `AdjustVolume` takes `value` plus optional `min` and `max`.
- A command with a field that it does not take gets an `Invalid` reply. Previously unknown fields
  were ignored, so a misspelled optional field, like `minimum` instead of `min` for
  `AdjustVolume`, was silently dropped and the command ran without it.

## Build changes (breaking)
- The `websocket` build feature is gone. The websocket server is now always built in, since every
  known packager and build script enabled it anyway, and the control interface is what the GUI and
  the python bindings talk to. `secure-websocket` remains optional and no longer implies anything.
  There are now no default features, so `--no-default-features` has no effect and can be dropped
  from build commands.
- The `asio-backend` build feature is gone, since ASIO is always included on Windows. Anyone
  building with `--features asio-backend` should drop the flag.
- The `32bit` build feature is gone. 32-bit float processing is now selected with the compiler
  flag `RUSTFLAGS="--cfg camillafloat_f32"` instead. Cargo features are unified across the whole
  dependency graph, so as a feature it could be switched on by any other crate in a build that
  uses CamillaDSP as a library. Anyone building with `--features 32bit` needs to switch to the
  new flag.
- The library is renamed from `camillalib` to `camilladsp`, matching the name of the crate on
  crates.io.
- The sample type `PrcFmt` is renamed to `CamillaFloat`. The active precision is now shown as
  `Sample precision` in `camilladsp --help`.

## Removed
- Dropped the Jack, Pulse and Bluez backends. On Linux, use the native PipeWire backend, or
  PipeWire's Pulse/JACK compatibility layers. PipeWire can also bridge Bluetooth A2DP directly.
