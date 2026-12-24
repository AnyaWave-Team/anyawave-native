# Remote plugins (`aw-plugin/1`)

A remote plugin is a separate program, in any language, that the server talks to over HTTP + JSON. It never runs
inside the server process, so a crash or a hang in a plugin cannot stop the server. Working example:
[`examples/hello-plugin.py`](../examples/hello-plugin.py).

## Manifest
Put one JSON object per file in `plugins.d/*.json` (folder: `AW_PLUGIN_DIR`), or put one object or an array in
`AW_REMOTE_PLUGINS`. Manifests are read once, at start-up; problems are printed in the start-up log.

```json
{
  "name": "hello",
  "protocol": "aw-plugin/1",
  "url": "http://127.0.0.1:9100",
  "token": "change-me",
  "description": "example plugin",
  "prefixes": ["hello:"],
  "hosts": [],
  "events": ["TrackStart", "TrackEnd"],
  "timeoutMs": 8000
}
```

| Field | Rules |
|---|---|
| `name` | required. 1-32 characters `a-z 0-9 - _`. Not a built-in name, `http` or `remote`. Must be unique |
| `url` | required. `http://` or `https://`, may have a path |
| `protocol` | optional; when present it must be `aw-plugin/1` |
| `token` | optional. Sent as the `Authorization` header, exactly as written |
| `description` | optional, cut at 120 characters; shown in `/v4/info` |
| `prefixes` | identifiers starting with one of these go to the plugin (at most 20) |
| `hosts` | links on these hosts or their subdomains go to the plugin (at most 20) |
| `events` | event names, with or without `Event`; `"*"` = all (at most 20) |
| `timeoutMs` | for `/load` and `/rest`; default 8000, kept between 500 and 30000 |

At most 20 remote plugins. Built-in plugins are asked first, so a remote plugin cannot take over their links.

The server never sends its own password to a plugin. A plugin should check the token and listen on a private
address: anyone who can reach it can call it. Over the network use `https://`, or the token travels in clear text.
Redirects are not followed.

## `POST {url}/load`
Request: `{"protocol":"aw-plugin/1","identifier":"hello:some song"}`

Answer with status 200 and one of:

```json
{"type":"track","track":{...}}
{"type":"search","tracks":[{...}]}
{"type":"playlist","name":"My list","tracks":[{...}]}
{"type":"empty"}
{"type":"error","message":"why"}
```

Track object:

| Field | Rules |
|---|---|
| `title` | required; a track without it is dropped |
| `author` | default `Unknown` |
| `lengthMs` | default 0. Give it when you know it: it helps to find the right audio |
| `audioUrl` | `http(s)` audio the player opens directly. Without it the audio is matched on SoundCloud / Audius |
| `uri` | public link shown to clients; default: `audioUrl` |
| `identifier` | default: `uri` |
| `artworkUrl`, `isrc` | optional |

At most 100 tracks are used. Successful answers are cached for `AW_PLUGIN_CACHE_SECONDS` (default 300).
Keep the whole answer small (a few MB at most).

## `POST {url}/events`
Request: `{"protocol":"aw-plugin/1","time":<unix ms>,"event":{...}}`, where `event` is the same object the Lavalink
websocket sends: `TrackStartEvent`, `TrackEndEvent`, `TrackExceptionEvent`, `TrackStuckEvent`,
`WebSocketClosedEvent`, each with `guildId`.

Delivery is fire and forget: the answer is ignored, there is no retry, the request times out after 5 s, and when
256 events are waiting for a plugin, new ones are dropped.

## `/v4/plugins/{name}/{path}`
`GET POST PUT PATCH DELETE`, with the server password, is forwarded to `{url}/rest/{path}` with the query string,
body and `Content-Type`; the plugin's token replaces the password. The plugin's status, content type and body are
passed back (body cut at 2,000,000 bytes). The path may use `A-Z a-z 0-9 / _ . ~ % -`, without `..`.
