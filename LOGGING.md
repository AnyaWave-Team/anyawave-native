# AnyaWave – the log (AW_LOG_*)

Everything is switched with environment variables (or in `application.yml`). Nothing to recompile, just restart.

## The easy log · log อ่านง่าย · el log fácil

One short line for each thing that happens: time, sign, text. This is what you get when you set nothing.

```
AW_LOG_LANG=en      # en, th or es
```

| | |
|---|---|
| `en` | `12:54:11  🎵 Room 9105: playing "Into You" - Altare (4:37)` |
| `th` | `12:54:11  🎵 ห้อง 9105: กำลังเล่น "Into You" - Altare (4:37)` |
| `es` | `12:54:11  🎵 Sala 9105: suena "Into You" - Altare (4:37)` |

- Without `AW_LOG_LANG` the language of the system is used (`LANG`), else English. In `application.yml`: `log_lang`.
- "Room 9105" is a Discord server: the last four digits of its id. "Bot 1234" is a bot, the same way.
- The time is the one of the computer. For another time zone set `TZ`, for example `TZ=Asia/Bangkok`.
- 🟡 is a warning, ❌ something that did not work.

What only helps a developer is left out. `AW_LOG_FORMAT=full` (in `application.yml`: `log_format`) brings back the technical log, in English,
and so does everything that asks for details: `AW_LOG_VERBOSE`, or `debug` / `trace` in a level or filter.

For developers: `say!` in `crates/aw-engine/src/say.rs` takes the text in all three languages, a missing one does not compile. A test
fails when a message has no text for people.

## When a problem is hard to find

```
AW_LOG_VERBOSE=1
```

Very detailed. Our own crates at TRACE, libraries that use the `log` crate (symphonia, ureq, rustls...) at DEBUG,
thread name + file:line on every line, a stats line every 10 s.
Set it to `0` (or remove it) to go back to the easy log.

`AW_LOG_VERBOSE=2` = everything, including tokio / hyper / tungstenite at DEBUG and every symphonia probe step. Extremely noisy.

## Fine tuning (all optional)

| Variable | Meaning |
|---|---|
| `AW_LOG_LEVEL` | level of aw_server / aw_engine / aw_voice: error, warn, info, debug, trace |
| `AW_LOG_DEPS` | level of every other library (default info, in the easy log error) |
| `AW_LOG_FILTER` | per-module levels, wins over everything: `aw_engine::producer=trace,aw_voice=debug,symphonia_core=trace,hyper=warn` (`RUST_LOG` is used when this is unset) |
| `AW_LOG_STATS_SECS` | seconds between the stats lines (0 = off, default 10 when verbose) |
| `AW_LOG_FORMAT` | `easy` (default), `full` (default when details are asked for), `compact`, `pretty` |
| `AW_LOG_LOCATION` | `1`/`0` file:line (default on when verbose) |
| `AW_LOG_THREADS` | `1`/`0` thread name (default on when verbose) |
| `AW_LOG_COLOR` | `1`/`0` colours (default: only on a terminal) |
| `AW_LOG_FILE` | also append every line to this file (no colours) |
| `AW_LOG_URLS` | `full` prints complete URLs. Default hides the query string, where signed links keep their token |

Secrets (voice token, session id, secret key, passwords) are never logged, at any level.

## What you get

* **source** – every open (host + path), time until the first byte, slow reads (1 s or more warns even without verbose),
  speed every 5 s (trace), a summary when the source is closed (bytes, reads, slowest read, where it ended, read error).
  If the format cannot be recognised the error says what the server really sent (web page / JSON / MP4 / cut-off MP3 ...).
* **producer** – probe result and every stream of the file, codec / rate / length, Opus passthrough vs. decode and why,
  skipped packets, seeks (with time taken), next-track queue, prefetch, crossfade plan and result, hand-offs,
  adaptive quality changes, a stats line per track, panic message of a crashed decoder (always).
* **scheduler** – per shard: players joining / leaving, how late ticks start, how long the work takes, stats line;
  warnings when a tick is very late, takes longer than its budget or the shard has to resynchronise.
* **voice sender** – first packet, pause / resume, packets dropped after a seek, every buffer underrun
  (250 ms or more = warning), track end, stats line.
* **voice gateway** – every opcode in both directions with its name (debug) and payload (trace, credentials hidden),
  handshake timings, UDP discovery, heartbeat round trip, close codes explained, every DAVE step with sizes
  and what triggered each transition.

## Render / Docker

Add the variable in the dashboard (Environment) or in docker-compose, for example `AW_LOG_LANG=th`, then redeploy.
