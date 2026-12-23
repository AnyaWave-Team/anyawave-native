# AnyaWave API v5 (preview)

Runs next to the Lavalink v4 API and drives the same players. Use v4's WebSocket (`/v4/websocket`) to get a
`sessionId` and events. Every request needs `Authorization: <password>`. The shapes may still change.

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
| `GET /v5/tracks?query=` | |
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

## Editing the queue safely
`GET P` and the queue answers carry `revision` (also sent as `ETag`). Send it back as `If-Match` on a queue edit:
if the queue changed in the meantime, nothing happens and the answer is 412.

## Retrying safely
Send `Idempotency-Key: <unique text>` with `POST P/queue/items` or `POST P/actions`. A repeat within 10 minutes
does nothing and returns the current state with `Idempotent-Replay: true`. Keys are kept in memory only.
