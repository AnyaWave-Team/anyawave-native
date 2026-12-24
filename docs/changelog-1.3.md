# AnyaWave 1.3 Beta 3 – Detailed Logging Improvements

The detailed logging implementation for AnyaWave 1.3 Beta 3 is now complete.

Verbose logging can be enabled or disabled using a single environment variable:

AW_LOG_VERBOSE=1

Set it to 0 or remove the variable to return to normal logging.

All tests passed successfully using cargo test --locked across the entire workspace.

I also tested the actual producer with both a regular audio track and a fake MP3 file containing HTML content, with AW_LOG_VERBOSE=1 enabled.

The logs were generated completely as intended. In the fake file test, the system returned the same probe reach EOF error you encountered previously, but now it also identifies the actual cause:

this is a web page / XML, not audio

# Additional Configuration Options

* AW_LOG_VERBOSE=2 – Enables all logging, including Tokio and Hyper logs. (Very noisy.)
* AW_LOG_FILTER="aw_engine::producer=trace,aw_voice=debug" – Allows you to specify logging levels for individual modules.
* AW_LOG_FILE=/path/aw.log – Writes logs to a file as well.
* AW_LOG_STATS_SECS=5 – Changes the frequency of statistics log entries. The default is 10 seconds when verbose logging is enabled.

# New Logging Details

1. Audio Sources

* Time taken to receive the first byte.
* Data transfer speed.
* Slow reads (≥1 second), which always trigger a warning even when verbose logging is disabled.
* A summary when the source is closed.

2. Producer

* Probe results.
* Detected codec.
* Reasons for using Opus passthrough or re-decoding.
* Seeking operations.
* Crossfade operations.
* Next-track prefetching.
* Panic messages when a decoder crashes (these were previously discarded).

3. Scheduler

* Execution time for every tick.
* How late each tick starts.
* Processing duration.
* Shard join and leave events.
* Warnings when the scheduler experiences unusually long delays.

4. Audio Sender

* Buffer underruns (≥250 ms), which always trigger a warning.
* Pause and resume events.
* Packets discarded after seeking.

5. Gateway and DAVE

* All opcodes in both directions, including their names.
* Timing information for each handshake stage.
* Heartbeat events.
* Detailed explanations of connection close codes.

# Logging Improvements

The initial transition executed message, which previously appeared twice, now includes a [via ...] suffix to identify the opcode responsible for each transition.

# Security and Privacy

Sensitive information is protected across all logging levels:

* Tokens, session IDs, and secret keys are never written to logs.
* URL query strings are hidden by default because signed URLs may contain authentication tokens.

If you need to display complete URLs for debugging purposes, you can enable:

AW_LOG_URLS=full

For more information about the additional environment variables and logging configuration, see LOGGING.md.

Known Issues – SoundCloud

Some SoundCloud tracks, particularly those returning not found errors or using encrypted HLS, are still unsupported or experiencing issues in Beta 3.

Currently, if a track cannot be played, the system will automatically skip it and continue through the playlist until the queue is empty.

This behavior will be improved in a future beta release.
# Note: This version is still in beta, so bugs and unexpected behavior may occur.


# AnyaWave V.1.3 Beta 2 – Probe Error Handling Improvements

Understanding the probe reach EOF at 190787 bytes error

The error means that the source delivered 190,787 bytes of data, but Symphonia could not identify the audio file format. As a result, the track could not be played.

* All voice/DAVE log entries are normal. They only indicate that the voice connection was established and are unrelated to this error.
* The initial transition executed message appearing twice is not an issue either.
* The exact root cause cannot be determined from the original log alone because it does not reveal what data was actually received.

The most likely causes are:

1. The source returned a web page or JSON response instead of audio, possibly due to an expired link or access restrictions.
2. The source returned an MP4/M4A container that Symphonia cannot read.

Improvements in producer.rs

The following changes have been implemented:

* Added initial byte inspection: AnyaWave now inspects the first bytes received from the source before passing the data to Symphonia. If probing fails, the error message will provide more specific information, such as:
    * The source delivered 190062 bytes and this is a web page / XML, not audio: "<!DOCTYPE html>..."
    * MP4/M4A container (brand "iso5") that Symphonia cannot read
* Added automatic retry: If the received data appears to be genuine audio but is truncated or no data is received, AnyaWave will attempt to reopen the source one additional time before giving up.
* Avoided unnecessary retries: Unsupported web pages, JSON responses, and container formats will not be retried because repeating the same request is unlikely to produce a different result.
* TrackException integration: These improved diagnostic error messages will also be forwarded to the bot through TrackException, making playback failures easier to diagnose.

# AnyaWave Update 1.3 Beta 1

Overview

This update focuses on reducing CPU usage, improving multi-room scalability, optimizing audio processing, reducing buffer memory consumption, and fixing Discord Voice Gateway connection issues.

The optimization process also identified and resolved an existing audio quality issue that could silently reduce encoding quality during playback startup and after seeking.

All primary test suites passed, and the server compiled successfully.



# 1. CPU Optimization

CPU usage has been optimized across several parts of the audio engine, particularly:

* Equalizer processing
* Audio effects
* Multi-room playback
* Playback speed and pitch processing
* Audio buffering and packet handling

CPU Benchmark

The following results represent CPU usage as a percentage of one CPU core, measured on a test machine. Actual results may vary depending on hardware and workload.

Scenario	Before	After	After + Eco
No filters (per room)	0.70%	0.80%	0.48%
15-band EQ (per room)	1.02%	0.85%	0.65%
Heavy effects (per room)	1.72%	1.43%	1.17%
Buffer waiting overhead (100 rooms)	13.6%	1.8%	Not measured

The no-filter result did not improve. The 0.1 percentage-point difference is likely within measurement variance.

Multi-Room Performance

A live playback benchmark with 40 concurrent rooms showed:

Metric	Before	After
Total CPU usage	34.8%	30.4%
Buffer configuration	Unchanged	Unchanged

This represents approximately a 13% reduction in CPU usage under the tested workload.

Tests also verified that the outgoing audio data remained byte-for-byte identical.

Playback Speed and Pitch Optimization

The playback speed and pitch processing path was significantly optimized, reducing CPU usage in this specific processing stage by approximately 5–6 times.

Processing Mode	Before	After
Speed 1.25x	0.49%	0.09%
Speed 0.8x	0.77%	0.13%
Pitch 1.2x	0.78%	0.16%

The output audio remained byte-for-byte identical across the tested cases.



# 2. Audio Quality Improvements

An existing adaptive encoding issue was discovered during performance testing.

Previously, when a track started or playback resumed after seeking, the adaptive quality controller could incorrectly interpret an empty buffer as a processing delay.

This caused the encoder to immediately reduce quality to its minimum level, then gradually recover over several seconds.

Fix

The adaptive controller now reduces encoding quality only when the buffer has previously filled and subsequently becomes genuinely low.

Result:

* Full encoding quality is maintained at playback startup.
* Seeking no longer triggers unnecessary quality degradation.
* Adaptive quality adjustments are based on actual buffer conditions.

This fixes a hidden audio quality issue rather than simply improving benchmark performance.



# 3. Buffer and Memory Optimization

The maximum buffer allocation per room was reduced by approximately 50%.

Additional changes include:

* Grouped buffer waiting to reduce CPU overhead.
* Reduced frame-mode buffers to approximately 1.3 seconds in both modes, down from 2.5 and 1.9 seconds.
* Improved buffer handling without changing the tested audio output.

RAM Measurements

Concurrent Rooms	Approximate RAM Usage
100 rooms	50–52 MB
Per room	Approximately 0.5 MB

Although the maximum buffer allocation was reduced, actual RAM usage remained around 52 MB at 100 rooms.

Therefore, a significant real-world RAM reduction has not yet been demonstrated.



# 4. Audio Encoding Optimization

Opus encoding remains one of the largest CPU consumers during normal playback, accounting for more than half of the remaining CPU workload.

An optional lower-complexity configuration is available:

AW_COMPLEXITY=4

In a previous benchmark, this reduced CPU usage from approximately 0.47% to 0.38% per room, representing roughly a 20% reduction while maintaining the same bitrate.

The AW_QUALITY=eco configuration provides another option:

* Reduces bitrate from 128 kbps to 64 kbps.
* Reduces CPU usage in the tested scenarios.
* Trades some audio quality for lower resource consumption.

These settings can be configured through Render environment variables.

Opus Library Evaluation

libopus 1.5.2 was tested but provided only approximately 5% improvement, which was within the measurement uncertainty.

It was therefore not adopted to avoid adding unnecessary Docker complexity.



# 5. Audio Frame Mode Optimization

Additional changes were made to improve frame-mode handling.

Changes

* Reduced buffer duration to approximately 1.3 seconds in both modes.
* Updated bench.rs to measure elapsed time rather than assuming a fixed 20 ms interval.
* Updated main.rs to log the active frame mode during startup.
* Included grouped buffer waiting and adaptive quality fixes from previous optimization work.

Benchmark Results

CPU usage per room with no filters, using an MP3 source:

Metric	20 ms Mode	10 ms Mode
Audio production	0.48–0.62%	0.55–0.67%
Packet sending	0.006%	0.011%

The 10 ms mode costs approximately 8–15% more CPU in audio production.

Most of this difference comes from the intentionally increased bitrate through AW_10MS_BOOST, which adds approximately 15%.

Packet-sending overhead remains very small.

AVX2 Evaluation

AVX2 compilation was tested but provided no measurable performance improvement and could introduce compatibility issues on some hosting environments.

It was therefore excluded.



# 6. Discord Voice Gateway Fix

A connection issue was identified in the latest New-Update branch, commit c652039.

Root Cause

The previous implementation preserved the port from the Discord voice endpoint when constructing the WebSocket URL.

However, the supplied endpoint port is not necessarily the WebSocket connection port.

Other implementations, such as discord.py, remove the supplied port and connect through port 443.

The previous implementation also validated endpoint strings too strictly, rejecting values containing trailing slashes, query parameters, or whitespace.

A previous workaround that removed everything after the hostname also discarded potentially important endpoint information.

Fixes

The endpoint handling and connection logic were revised to:

* Normalize endpoint values before constructing the WebSocket URL.
* Remove the supplied port when constructing the connection URL.
* Accept a wider range of endpoint formats.
* Improve validation and diagnostic logging.
* Report invalid endpoint values directly in the logs.

If a connection fails, logs now provide the attempted URL and the server response.

Invalid endpoint values are reported in the following format:

invalid voice endpoint: "..."

This makes future connection failures easier to diagnose.



# 7. Testing and Validation

The following validation work was completed:

* Primary test suite passed.
* 33 core tests passed.
* Audio output integrity tests passed.
* Multi-room performance tests completed.
* Buffer and frame-mode benchmarks completed.
* Voice Gateway endpoint tests passed.
* Full server compilation succeeded.

Important: The latest Voice Gateway fix has passed compilation and automated tests, but has not yet been verified through a real Discord connection.



# 8. Known Trade-offs and Remaining Work

Some optimizations were intentionally not adopted because their benefits were too small or required unnecessary complexity.

* AVX2 provided no measurable improvement.
* libopus 1.5.2 provided only approximately 5% improvement.
* Further Opus CPU reductions require lowering encoding complexity or bitrate.
* RAM improvements have not yet demonstrated a significant reduction in actual measured usage.

Disk space was also exhausted by multiple build directories. Unused build artifacts are being cleaned up before running additional tests.



# Summary

This update delivers improvements across CPU efficiency, multi-room scalability, audio processing, buffer management, and Discord Voice Gateway reliability.

The most significant results include:

* Approximately 13% lower CPU usage with 40 concurrent rooms.
* Approximately 5–6x lower CPU usage in the optimized speed and pitch processing stage.
* Approximately 87% lower buffer-waiting overhead in the 100-room benchmark.
* Improved adaptive encoding behavior at playback startup and after seeking.
* Reduced maximum buffer allocation.
* Improved endpoint validation and connection diagnostics.

The focus remains on measurable performance improvements while preserving audio output integrity and maintaining compatibility with the existing architecture.

# Note: This release is currently in beta and may contain bugs or unexpected issues.
