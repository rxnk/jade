# Operations

## Logs

Each line holds the UTC time, the level, the component, a message and `key=value` details.

```
07:14:13.917  INFO  rest       loaded  kind=search tracks=10 ms=553 identifier="scsearch:lofi beats"
07:14:15.413  INFO  player     audio started  guild=7 start_ms=412 resolve_ms=238 open_ms=150 codec=opus hz=48000 channels=2 kbps=131 ping_ms=24 source=applemusic
07:17:48.990  INFO  player     track ended  guild=7 reason=finished played=3:33 of=3:33 underrun_ms=0 decode_speed=212x title="Never Gonna Give You Up"
07:18:13.661  INFO  metrics    stats  players=3 playing=2 ping_ms=26 max_ping_ms=31 cpu=1.9% machine=0.8% busiest_core=4.7% cores=12 threads=22 memory=41.2MB frames_per_min=6000 nulled_per_min=0 encoded_per_min=0 uptime=2h03m
```

Under systemd, `journalctl -u jade -f -o cat` follows the log in color.

| Field | Meaning |
|---|---|
| `start_ms` | From the play request to the first audio sent to Discord |
| `resolve_ms`, `open_ms` | The parts of it spent finding the stream and opening it |
| `ping_ms` | Round trip to Discord's voice gateway; in the stats line, the average of all players |
| `max_ping_ms` | The highest of them |
| `underrun_ms` | How long a playing track had no audio ready |
| `decode_speed` | Decoding speed relative to playback |
| `cpu` | Share of one core used by jade; 200% is two cores |
| `machine` | Load across all cores, including other processes |
| `frames_per_min` | Voice frames sent; one player is 3000 per minute |
| `nulled_per_min` | Frames a playing track could not fill |
| `encoded_per_min` | Frames jade had to encode |

`/v4/stats` reports CPU, memory and frame counts in Lavalink's format.

## YouTube

Some of the visitor tokens YouTube issues are refused part of the way through certain videos.
jade checks that a stream can be read to its last byte before playing it, and retries with up
to four fresh tokens.

If all are refused, it falls back to yt-dlp, which takes 2 to 4 seconds. The fallback works
best with a JavaScript runtime such as deno installed. Age-restricted videos also need the
cookies of a signed-in account, set through `JADE_YTDLP_COOKIES`.
