# AnyaWave v1.2.1 — Changelog

# ✨ New Plugins & Integrations

Music Source Plugins

Added support for five additional music platforms:

* Audius & Bandcamp — Supported as both streaming sources and metadata providers.
* QQ Music, JOOX & Amazon Music — Metadata-only integrations. When a track is played, AnyaWave matches the metadata with another available streaming source.

Radio Plugin

Added a radio plugin powered by Radio Browser.

* Uses the public Radio Browser database.
* Free to use and does not require an API key.
* Provides access to a database containing more than 50,000 radio stations.
* Supports compatible open audio streams, including MP3, AAC, Ogg, and FLAC.
* No DRM is involved in these open streams.
* Enabled by default. To disable it, remove radio from AW_PLUGINS.

Optional Environment Variables

Variable	Description
AW_RADIO_SERVER	Specifies a custom Radio Browser server.
AW_RADIO_RESULTS	Sets the maximum number of search results (1–30, default: 15).

Radio Limitations

* Live HLS streams (.m3u8) are excluded because the engine’s current HLS reader only supports recorded streams.
* Unavailable stations, video streams, and unsupported audio formats such as WMA and RealAudio are filtered out. Therefore, the number of playable stations is lower than the database’s total of 50,000+ stations.
* AAC+ (HE-AAC) stations can be played, but the decoder does not support SBR. Audio may therefore sound less clear or less full than expected.
* Currently, the plugin does not display now-playing information through ICY metadata.
* Radio tracks have a duration of 0 and use isStream: true to prevent the engine from scheduling end-of-track crossfades.

⸻

#  Bug Fixes

Discord Voice Connection — HTTP 404

Fixed the following connection error:

voice closed: code=1006
reason=connect: HTTP error: 404 Not Found

Observed Behavior

The issue first appeared at 02:16, before the plugin deployment at 02:20. This confirms that the issue was not caused by the newly deployed plugins.

Root Cause

Starting in December 2026, Discord began including an additional path in voice endpoints, for example:

enam.discord.media:443/<channel id>

The WebSocket URL must use the complete endpoint:

wss://<endpoint>/?v=8

The previous implementation removed the endpoint path before constructing the WebSocket URL. As a result, it connected to:

enam.discord.media/?v=8

instead of preserving the complete endpoint, resulting in HTTP 404 responses.

The bot was forwarding the endpoint correctly. The issue was in the server-side connection handling. Other clients also reported the same 404 behavior on December 6.

What Changed

connection.rs

Updated the file located at:

crates/aw-voice/src/connection.rs

Changes include:

* Added endpoint normalization before connecting. This includes removing the URL scheme and whitespace, normalizing hostname casing, and removing trailing dots.
* Invalid endpoint values that do not match the expected hostname format are rejected immediately.
* Preserved the complete endpoint path when constructing the WebSocket URL.
* The connection now tries the following URL formats:
    * .../<id>/?v=8 — The format used by official clients.
    * .../<id>?v=8 — An alternative format if the first attempt fails.
* Preserved the original port. Removing it could reintroduce the previously fixed error 4006.
* Added a fallback connection attempt using the standard port when the initial endpoint connection is rejected. This fallback is only used after the first attempt fails.
* Improved connection logging to include the destination host, error message, and a shortened version of Discord’s response body.

Example:

voice[123] websocket to c-xxx.discord.media:2096 failed:
HTTP error: 404 Not Found body: ...

gateway.rs

* Added channel_id to the Identify payload as a string, matching the behavior of official clients and addressing reports that regional voice servers may require it.

Testing Status

* All three new regression tests passed.
* All existing tests passed.

⸻

# Opus Audio Transmission Modes (Experimental)

AnyaWave now supports two audio frame modes:

Mode	Description
20 ms	Default mode. Sends one 20 ms audio packet every 20 ms.
10 ms	Low-latency mode. Sends one 10 ms audio packet every 10 ms.

The 20 ms mode remains the default and continues to work as before.

Note: The 10 ms mode has not yet been tested in a real Discord voice channel. If you experience unexpected audio behavior, switch back to 20 ms and restart the service.

How to Enable 10 ms Mode

Set the following option in application.yml:

audio:
  frame_ms: 10

Alternatively, use the environment variable:

AW_FRAME_MS=10

You can verify the selected mode in two places:

* Startup logs: Voice frame mode
* /v4/stats: frameStats.frameMs

⸻

# ⚙️ 10 ms Performance Optimizations

Several changes were made to reduce the overhead of 10 ms transmission while maintaining audio quality.

Bitrate Adjustment

Shorter frames introduce additional bitrate overhead. To compensate, AnyaWave automatically applies a 15% bitrate increase through:

AW_10MS_BOOST

If AW_BITRATE is explicitly configured, the specified bitrate is used directly without the additional boost.

Packet Processing

* Transport::seal — Removed per-packet memory allocations while preserving the exact output bytes.
* AW_10MS_PASSTHROUGH=1 — Allows original Opus packets that have not passed through audio filters to be forwarded directly as 20 ms packets, without decoding and re-encoding. This avoids additional CPU usage and preserves the original encoded audio. Disabled by default to ensure all packets use 10 ms framing.
* AW_10MS_LOWDELAY=1 — Reduces encoder look-ahead by 2.5 ms. Disabled by default because the trade-off is currently not worthwhile for music playback.

⸻

# 📌 Important Notes

* At the same bitrate, 10 ms frames do not inherently provide better audio quality than 20 ms frames.
* The main benefit is reduced latency during seeking, skipping tracks, and changing audio filters.
* The trade-off is twice the packet transmission frequency.
* With the automatic bitrate boost, the average bitrate increases from 128 kbps to approximately 148 kbps.
* Measured encoding CPU usage is approximately 0.7–1.0% of a single CPU core per stream, with similar results in both modes.

⸻

AnyaWave v1.2.1 :)
