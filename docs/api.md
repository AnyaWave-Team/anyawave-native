# AnyaWave HTTP API

Lavalink v4 style REST + WebSocket, plus AnyaWave extras (marked **extra**).

## Login
Send the server password in the `Authorization` header. Only `/version` and `/health` need none.

For players that can only open a URL (a browser, VLC), `GET /hifi/link` makes a link to `/hifi/stream` that works without
the password: `{"path": "/hifi/stream?...&until=...&sig=...", "expiresAt": <ms>}`. Put the address of the server in front of
`path`. It plays that one song with those settings, for an hour (`ttl=<seconds>`, at most 86400). A restart of the server
ends all links. A link that does not work any more answers `403`.

The password in the URL (`?key=<password>`) is not accepted: URLs end up in proxy logs and browser histories.
`AW_HIFI_URL_KEY=on` allows it again for `/hifi/stream`, for a client that cannot be changed.

Too many wrong passwords from one address: `429` with `Retry-After`. An IPv6 address counts together with its whole /64.
Too many logins at once right after a start: `503` with `Retry-After`. It says nothing about the password, just try again.

A connection has to send its first request within 20 seconds, and is closed after 150 seconds without another one (a
WebSocket is not). When all `/hifi/stream` slots are taken, a listener who has stopped taking data loses its slot.

## Errors
Every 4xx / 5xx answer (except answers passed through from remote plugins):
`{"timestamp", "status", "error", "message", "path"}`

## Endpoints
| Method and path | What it does |
|---|---|
| `GET /version`, `GET /health` | version text, `ok` |
| `GET /v4/info`, `GET /v4/stats`, `GET /metrics` | node information, statistics, Prometheus text |
| `GET /v4/websocket` | events. Headers: `Authorization`, `User-Id`, `Client-Name`, `Session-Id` (to resume) |
| `PATCH /v4/sessions/{sid}` | `{resuming, timeout}` |
| `GET /v4/sessions/{sid}/players` | all players of a session |
| `GET`, `PATCH`, `DELETE /v4/sessions/{sid}/players/{guildId}` | one player (below) |
| `GET /v4/loadtracks?identifier=` | look up a link or search |
| `POST /v4/loadtracks` **extra** | `["id", ...]`, 1 to 50, answers in the same order |
| `GET /v4/decodetrack?encodedTrack=`, `POST /v4/decodetracks` | decode `encoded` (at most 1000) |
| `GET /v4/filters` **extra** | every filter the server understands |
| `GET /v4/routeplanner/status`, `POST /v4/routeplanner/free/...` | there is no route planner |
| `/v4/plugins/{name}/...` | forwarded to a remote plugin |
| `GET /hifi/tiers`, `GET /hifi/link?url=&tier=&format=&t=&filters=&ttl=`, `GET /hifi/stream?url=&tier=&format=&t=&filters=` **extra** | audio over HTTP (needs ffmpeg). `tier`: `efficient`, `high`, `lossless` (default), `hires`, `studio` (all bits of the source, up to 768 kHz). With `high`, a source that is AAC already (most of SoundCloud) is sent as it is, without `filters`; with `AW_LIGHT=on` so are MP3 (then `Content-Type` is `audio/mpeg`) and the AAC in an MP4 file. A song from the Internet Archive plays from its FLAC or WAV original if there is one that comes fast enough (not with `efficient`, not with `t`) |

## Player update (`PATCH .../players/{guildId}`)
`track {encoded | identifier, userData}`, `position`, `endTime`, `volume` (0 to 1000), `paused`, `filters`,
`voice {token, endpoint, sessionId, channelId}`, and **extra**: `crossfade {durationMs, mode}`, `nextTrack {encoded}`.
`?noReplace=true` leaves a playing track alone: `position`, `endTime` and `paused` in that request are then ignored.
As with Lavalink a new `track` plays even when the player was paused, unless the request says `"paused": true`.

A field of the wrong type answers `400` and nothing is changed. `null` means "not sent" (`track.encoded: null`
stops, `endTime: null` clears). Decimal `volume`, `position` and `endTime` are rounded.

`identifier` is looked up like `/v4/loadtracks`: a search plays its first hit; a playlist, nothing found or a
failed lookup answers `400` and the player stays as it was.

## Queue **extra** (`.../players/{guildId}/queue`)
| Request | Body |
|---|---|
| `GET` | returns `{tracks, history, repeat}` |
| `POST` | `{"identifiers": [...]}` or `{"tracks": [{"encoded", "userData"}]}`, optional `position` |
| `PATCH` | `{"repeat": "off" \| "track" \| "queue"}` |
| `DELETE`, `DELETE .../{index}` | clear, remove one |
| `POST .../shuffle`, `/skip`, `/previous`, `/move` | move: `{"from": 0, "to": 3}` |

## Diagnostics (off by default)
Set `AW_DEBUG_ENDPOINTS=1` to enable `/antutu/start|status|stop|report`, `/debug/probe?url=&secs=` and `/debug/sc?url=`.

## The `encoded` track
Lavalink (lavaplayer) binary format, version 3. Tracks from plugins carry one extra source-specific text field
(the real playable address) just before the position. Strings made by older AnyaWave versions (base64 of JSON)
are still accepted and come back in the new format.

Going back to an older server version: it cannot read the new strings, so queues a bot saved in between must be
looked up again.
