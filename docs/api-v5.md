# AnyaWave API v.1.4.1 (preview)

Served under `/v5`. Runs next to the Lavalink v4 API and drives the same players. Connect to `/v5/websocket` to get a `sessionId`
and events (v4's WebSocket also works). Every request needs `Authorization: <password>`. The shapes may still change.

## Errors
```json
{"error": {"code": "revision_mismatch", "message": "the queue changed: read it again and retry", "status": 412}}
```
Codes: `invalid_request`, `unauthorized`, `not_found`, `session_not_found`, `player_not_found`,
`method_not_allowed`, `conflict`, `revision_mismatch`, `body_too_large`, `rate_limited`, `unavailable`, `internal`.
Unknown body fields are refused, also inside `filters` and `crossfade`. Bodies are limited to 256 KiB.
`voice.channelId` is required. `positionMs` or `endTimeMs` with nothing playing is a `conflict`.

## Endpoints
`P` = `/v5/sessions/{sessionId}/players/{guildId}`

| Method and path | Body |
|---|---|
| `GET /v5`, `GET /v5/node` | |
| `GET /v5/websocket` | headers `User-Id`, optional `Session-Id` |
| `PATCH /v5/sessions/{sessionId}` | `{"resuming":true,"timeoutSeconds":60}` |
| `GET /v5/tracks?query=` | |
| `GET /v5/plugins` | |
| `GET /v5/sessions/{sessionId}/players` | |
| `GET P`, `DELETE P` | |
| `PATCH P` | `voice{token,endpoint,sessionId,channelId}`, `track{encoded\|query,userData}`, `positionMs`, `endTimeMs`, `paused`, `volume`, `filters`, `crossfade`, `noReplace` |
| `POST P/actions` | `{"type":"pause"\|"resume"\|"stop"\|"skip"\|"previous"}`, `{"type":"seek","positionMs":n}` or `{"type":"seek","byMs":-10000}` |
| `GET P/queue`, `DELETE P/queue` | |
| `PATCH P/queue` | `{"repeat":"off"\|"track"\|"queue"}` |
| `POST P/queue/items` | `{"tracks":[{"encoded"\|"query","userData"}],"position":0}` (at most 50 queries) |
| `DELETE P/queue/items/{index}` | |
| `POST P/queue/move` | `{"from":0,"to":3}` |
| `POST P/queue/shuffle` | |
| `POST P/queue/undo` | |
| `POST P/queue/jump` | `{"index":3}` |
| `POST P/queue/dedupe` | |
| `GET P/sleep`, `DELETE P/sleep` | |
| `PUT P/sleep` | `{"afterMs":1800000,"action":"pause"\|"stop"}` |
| `GET P/events` | |
| `GET /v5/presets` | |
| `POST P/queue/fair` | `{"by":"requester"}` |
| `GET P/queue/timeline` | |
| `GET P/snapshot` | |
| `PUT P/snapshot` | the body `GET P/snapshot` returned (up to 2 MiB) |

## WebSocket
`GET /v5/websocket` with `Authorization` and `User-Id` (the bot's user id). Every message is a JSON object with a `type`.

| `type` | Fields |
|---|---|
| `ready` | `sessionId`, `resumed`, `resuming`, `timeoutSeconds`, `players` (guild ids) |
| `player` | `guildId`, `player`: like `GET P`, but `queue` is only `{length, repeat, revision}` |
| `position` | `guildId`, `positionMs`, `pingMs` (every 5 s while playing) |
| `playerDestroyed` | `guildId` |
| `response` | `id`, `status`, `body`: the answer to a `request` |
| `trackStart` | `guildId`, `track` |
| `trackEnd` | `guildId`, `track`, `reason` |
| `trackException` | `guildId`, `track`, `error{message,severity}` |
| `trackStuck` | `guildId`, `track`, `thresholdMs` |
| `queueEnd` | `guildId` |
| `voiceClosed` | `guildId`, `code`, `reason`, `byRemote` |
| `stats` | like `GET /v5/node`, plus `frameStats` (once a minute) |

`player` is sent for every player on connect, then on each change (checked twice a second, and right after a
request). Read the queue over REST when `revision` changes.

Without resuming, the session and its players are destroyed when the socket closes. To keep them, send
`PATCH /v5/sessions/{sessionId}` with `resuming: true`, then reconnect within `timeoutSeconds` with the header
`Session-Id`. Events from the gap are delivered after `ready`.

### Commands over the socket
```json
{"type":"request","id":"1","method":"POST","path":"/players/123/actions","body":{"type":"pause"}}
{"type":"response","id":"1","status":200,"body":{"guildId":"123","status":"paused"}}
```
(the response body is shortened here: it is what REST returns.)
`path` starts with `/players` (of this session), `/tracks`, `/presets` or `/node`, and takes the same methods and
bodies as REST. `ifMatch` and `idempotencyKey` stand for the two headers. A response without content has `body: null`.

Requests about the same player run in the order sent; different players do not wait for each other. At most 32 run
at once (429 beyond that). A request already accepted is still carried out if the socket closes, but its response
is not kept, so use `idempotencyKey` when you may have to send it again.

## Editing the queue safely
`GET P` and the queue answers carry `revision` (also sent as `ETag`). Send it back as `If-Match` on a queue edit:
if the queue changed in the meantime, nothing happens and the answer is 412.

## Retrying safely
Send `Idempotency-Key: <unique text>` with `POST P/queue/items` or `POST P/actions`. A repeat within 10 minutes
does nothing and returns the current state with `Idempotent-Replay: true`. Keys are kept in memory only.

## Live events
`GET P/events` is a server-sent event stream. Each `player` event carries the same body as `GET P`: one right away,
one on every change (checked twice a second, so very short changes can be missed), and one every 10 s while playing.
The stream ends when the player is destroyed. At most 64 streams are open at once (429 beyond that).
It needs the `Authorization` header, so a browser's `EventSource` cannot open it directly.

## Plugins
`GET /v5/plugins` lists the loaded source plugins and how they are doing since the server started:
```json
{"plugins": [{"name": "joox", "sourceName": "joox", "description": "...", "status": "ok", "loads": 12, "errors": 1, "averageMs": 840,
  "pausedForMs": null, "lastError": {"time": 1798113646478, "message": "joox: song not found"}}]}
```
`status` is `ok`, `failing` (the last load gave an error), `paused` or `unused`. Loads answered from the cache are not counted.
After 3 failures in a row that each took 5 s or more, a plugin is paused for 60 s: its links answer with an error at once
instead of making everybody wait. Quick errors such as "not found" never pause a plugin.

A YouTube link with both a video and a list (`watch?v=..&list=..`) gives the playlist, and `playlist.selectedTrack` is the
place of that video. Played with `track.query`, only that video plays; added to the queue, the whole list is added.

## Undo, jump, dedupe
`queue/undo` takes back the last v5 queue edit (add, remove, move, shuffle, clear, dedupe), up to 5 steps. It only
works while the queue is still what that edit left: once a track has moved on, or another API changed the queue,
the answer is 409. It does not stop a track that already started, and does not undo `repeat`.
`queue/jump` plays the track at `index` now. The tracks before it are dropped (with `repeat: queue` they go to the back).
`queue/dedupe` removes songs that are already playing or earlier in the queue (same source and identifier).

## Sleep timer
`PUT P/sleep` pauses (default) or stops playback after `afterMs` (1 s to 24 h). A new one replaces the old one.
The player view shows it as `sleep: {remainingMs, action}` or `null`. Kept in memory only.

## Fair order
`queue/fair` reorders the queue so requesters take turns. `by` names the `userData` field that says who asked
(tracks without it count as one requester). Each requester's songs keep their order, and whoever asked for the
current track goes last. It reorders once: call it again after adding. `queue/undo` takes it back.

## Timeline
`queue/timeline` gives `startsInMs` for every queued track and `endsInMs`. A value is `null` when it cannot be
known (after a live stream or unknown length, or with `repeat: track`). It ignores speed filters, crossfade and pauses.

## Snapshot
`GET P/snapshot` returns the current track and position, queue, repeat, volume, paused, filters and crossfade.
`PUT P/snapshot` replaces a player with it, creating the player if needed, on any session or guild.
Voice details, play history, undo steps and the sleep timer are not included; send `voice` separately.
