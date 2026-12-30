# AnyaWave v1.4 Changelog

# Changes

* /hifi/stream and /debug/* no longer accept passwords through the ?key= URL parameter. Authentication must now be provided through the Authorization header instead.
    * If your media player only supports URL-based authentication, request a temporary link using GET /hifi/link.
    * Alternatively, enable AW_HIFI_URL_KEY=on to restore the previous authentication method for /hifi/stream.
* GET /hifi/tiers now requires authentication.
* Increased the default bitrate from 128 to 192 kbps, raising network usage from 58 to 86 MB per hour per room.
* Default logs now use a more human-readable format. Set AW_LOG_FORMAT=full to enable detailed technical logs.
* Building from source now requires Rust 1.94 or later.

# Light Mode (AW_LIGHT=on)

* Uses a custom-built Opus encoder, still delivering 192 kbps at a 20 ms frame interval on AVX2-capable CPUs.
* Supports 96–320 kbps. If AW_COMPLEXITY is not explicitly configured outside this range, the encoder falls back to libopus.
* Identical tracks played repeatedly or simultaneously across multiple rooms are encoded only once and shared.
* Music processing uses approximately half the CPU resources of the standard mode.
* Only the next track is preloaded.
* Reduces thread wake-ups, sends two packets at a time, and scales across multiple CPU cores when a single core is insufficient.

# Max Mode (AW_MAX=on)

* Delivers 510 kbps at complexity 10, at the cost of higher CPU, RAM, and network consumption.
* Applies pre-emptive volume reduction to prevent audio clipping.
* Selects source files based on their actual audio frequency content and continues searching until it finds a file reaching 19 kHz.
* Improves 44.1 kHz to 48 kHz resampling precision.
* Downloads entire tracks in a single operation.
* Supports lossless playback of original audio files from Internet Archive in Discord voice channels.
* Cannot be combined with Light Mode or used on systems with less than half a CPU core available.

# Audio Quality and Hi-Fi

* Default quality is now 192 kbps at complexity 1, replacing 128 kbps at complexity 6.
* Low-end systems use 144 kbps, temporarily falling back to 128 kbps if the system cannot handle the workload.
* AW_QUALITY=max supports up to 510 kbps, while high supports up to 320 kbps.
* Quality and bitrate can also be configured through application.yml.
* Studio-level Hi-Fi supports sample rates up to 768 kHz.
* WAV playback preserves the full original audio resolution.
* Hi-Fi supports original FLAC files from Internet Archive when downloads complete in time.
* Hi-Fi now directly passes through AAC streams from SoundCloud, reducing CPU usage from 15 seconds to just 0.1 seconds per track.
* Files that require AAC transcoding now consume approximately 50% less CPU.
* When multiple versions of the same track are available, the version with the highest bitrate is selected.

# Improved Music Matching and Search

* Compares actual audio against 30-second samples from Deezer or iTunes instead of relying solely on track titles.
* Configure matching behavior using AW_SOUND_CHECK=off|strict.
* Searches multiple sources simultaneously, including Internet Archive. This can be disabled with AW_ARCHIVE=off.
* More aggressively filters out remixes, covers, karaoke versions, and incorrectly renamed files.
* Skips music video intros and extracts individual tracks from long recordings, such as full albums.
* Automatically restores normal playback speed when only slowed-down or sped-up versions are available.
* Supports Japanese title formats such as ARTIST「SONG」 and SONG / ARTIST.
* Improved detection of radio edits containing featured artists.
* Saves matching results in aw-matches.json, preserving them across server restarts.
* Verified matches are cached for 30 days.
* When AW_YOUTUBE_DIRECT is enabled, tracks that cannot be matched to an original source are searched directly on YouTube through yt-dlp.

# Music Sources

* Added YouTube Music support for:
    * Tracks
    * Albums
    * Playlists
    * Artists
    * Radio
    * ytmsearch
* YouTube playlist support increased to 200 entries, including mixes and channel-based playlists.
* YouTube connections now prioritize IPv4 and avoid the 10-minute video verification page when bot verification is triggered.
* Fixed JOOX and QQ Music integrations that previously failed to work.
* Added support for Apple Music artist links and SoundCloud profiles.
* spsearch now falls back to Deezer when no Spotify API key is available.
* Unresponsive services are temporarily suspended for 60 seconds.
* Service status is available through GET /v5/plugins.
* Improved track URL resolution speed. For example, QQ Music resolution decreased from 0.96 to 0.25 seconds.
* Maintains warm connections to QQ Music and JOOX for 30 minutes.
* Configurable through AW_KEEP_WARM_MIN.

# Performance and Low-End Hardware

* AAC and MP3 decoding now consume approximately 50% less CPU.
* Volume adjustment CPU usage has been reduced to one-tenth of its previous level.
* Reduced RAM consumption.
* Idle servers now enter a reduced-activity state.
* Audio playback resumes in 11 ms after skipping a track, down from 110 ms.
* Systems with less than half a CPU core available prioritize music playback over other tasks.
* Identical tracks share a single encoding process across all rooms.
* Audio quality automatically scales down in stages when CPU resources become insufficient.
* Added AW_FRAME_MS=5 for lower latency.
* Added AW_PACKET_MS=60, combining three frames into a single packet.
* Both options are disabled by default because Discord officially specifies a 20 ms frame interval.

# Bug Fixes, Security, and Logging

* Fixed an issue where the beginning of the next track could be missing by 4.5 seconds.
* Fixed segmented MP4 files being skipped when crossfade was enabled.
* Fixed tracks disappearing, being duplicated, or displaying incorrect titles when modifying the queue during crossfade.
* Fixed queues unexpectedly growing when pressing the previous-track button in loop mode.
* Source streams are now retried after 5 seconds of silence instead of waiting 20 seconds.
* Discards stale incoming Discord data remaining in buffers.
* Disconnects /v4/websocket connections that remain stuck for more than 10 seconds.
* Updated Discord’s audio encryption library, addressing 10 security vulnerabilities.
* Fixed benchmark results incorrectly reporting zero scores because packets from unrelated programs were included.
* Human-readable logs now support Thai, English, and Spanish through AW_LOG_LANG.
* Error logs now include suggested troubleshooting steps.

⸻

# AnyaWave v1.4 Benchmark Results

The second round of benchmark testing is now complete.

AnyaWave 1462561 outperformed Lavalink 4.3.0 in almost every measured category, with YouTube search speed being the only category where Lavalink remained faster.

Benchmark Comparison
AnyaWave v1.4 — Benchmark Comparison

Metric	Standard	Light	Lavalink 4.3.0	Max
Startup Time	0.05 s	0.15 s	8.8 s	0.05 s
CPU (100 Rooms, % of 1 Core)	41.8%	15.7%	68.9%	123.9%
RAM (100 Rooms)	160 MB	155 MB	520 MB	1,711 MB
YouTube URL Resolution	0.48 s	0.52 s	0.57 s	0.54 s
YouTube Search	0.55 s	0.50 s	0.34 s	0.49 s
Maximum Tested Rooms Passed	600+	600+	600+	300+



# Benchmark Notes

* The first three configurations were tested at approximately 100 kbps.
* Max Mode uses its default 510 kbps bitrate, resulting in significantly higher resource consumption.
* All configurations passed the highest room counts tested. Therefore, the actual maximum capacity has not yet been determined.
* At 600 rooms, Light Mode consumed less than one CPU core, while Lavalink consumed approximately 3.6 CPU cores.
* The lower 200–300 room results reported earlier were caused by my simulated audio receiver failing to keep up with incoming data.

Testing Methodology and Limitations

All benchmarks were conducted using Grok Bot.

Synthetic audio was used for measurements and evaluated through software rather than human listening tests.

The audible difference between 192 kbps and 510 kbps may be difficult for human listeners to distinguish. The more noticeable improvement is likely to be Max Mode’s audio clipping prevention.

# Important limitations:

* All tests were performed in a simulated Discord environment.
* DAVE encryption was not enabled during testing.
* Long-term stability has not yet been verified.
* Results should not be interpreted as confirmed production capacity.

These results represent the current benchmark performance of AnyaWave v1.4 and will require further real-world testing to establish long-term reliability and maximum scalability.

# AnyaWave v.1.3 -Changelog

# ใหม่

AnyaWave API v.1.3 (preview, ที่ /v5) ใช้คู่กับ Lavalink v4: คิวในเซิร์ฟเวอร์, undo / jump / dedupe, sleep timer, snapshot และ WebSocket สำหรับอีเวนต์และคำสั่ง
ปลั๊กอินภายนอก (เขียนด้วยภาษาอะไรก็ได้) และแหล่งเพลงเพิ่ม เช่น วิทยุและ Mixcloud
ล็อกแบบละเอียด
แก้ไข

player ไม่ถูกสร้างค้างใน session ที่ปิดไปแล้ว
ข้อควรรู้

API /v5 ยังเป็น preview และ WebSocket ของ v5 ยังไม่ได้ทดสอบเล่นเพลงจริงกับ Discord
English

AnyaWave API v.1.3 (preview, under /v5) alongside Lavalink v4: server-side queue, undo / jump / dedupe, sleep timer, snapshots, and a WebSocket for events and commands.
Remote plugins in any language, more sources such as radio and Mixcloud, detailed logging.
Fixed: players are no longer created in a session that has already closed.
Note: /v5 is a preview; its WebSocket has not been tested with real playback on Discord.
Docs: API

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
