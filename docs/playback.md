# Playback

## Filters

jade supports `volume`, `equalizer`, `karaoke`, `timescale`, `tremolo`, `vibrato`,
`distortion`, `rotation`, `channelMix` and `lowPass`, with Lavalink's fields and defaults.
Changes are blended in over 100 ms. Some behave differently from Lavalink on purpose:

| Filter | Difference |
|---|---|
| `equalizer` | The track is lowered by half of the largest boost, in decibels. A limiter handles any peak still above full scale. |
| `karaoke` | Works per frequency: what both sides share is removed above `filterBand`, and instruments on the sides stay in stereo. It does not cancel out on a mono speaker. The track is heard 85 ms later. |
| `rotation` | Circles the head: the far ear hears the track later, quieter and duller, and bass stays in the middle. |
| `timescale` | Factors are held between 0.25 and 4. Equal `speed` and `pitch`, as in nightcore, only resamples the track. |
| any | A filter sent as `{}` is off. |

Three more go in `pluginFilters`:

| Filter | Fields | Effect |
|---|---|---|
| `tone` | `bass`, `treble` in decibels, default 0 | Shelves below 105 Hz and above 6.5 kHz. Loud kicks get less of the boost, so the limiter leaves the rest of the track alone. |
| `muffle` | `cutoff` in Hz, default 500 | The track through a wall: only what is below the cutoff, mostly mono. |
| `reverb` | `mix` 0 to 1, default 0.25; `seconds`, default 2; `damping` in Hz, default 6000 | A room. Shorter reverbs are smaller rooms. |

A club bathroom, for example:

```json
{"volume": 0.75, "pluginFilters": {"tone": {"bass": 5}, "muffle": {"cutoff": 420}, "reverb": {"mix": 0.4, "seconds": 1.1, "damping": 3500}}}
```

## Crossfade and gapless playback

`PATCH /v4/sessions/{session}/players/{guild}` accepts three extra fields. Without them jade
behaves as Lavalink does. `/v4/info` includes `"crossfade": true` so that clients can detect
support.

| Field | Description |
|---|---|
| `crossfadeMs` | 0 to 15000, default 0. Kept on the player. |
| `bitrate` | Bitrate of the voice channel in bit/s. Audio jade encodes itself uses it, from 256000 (the default) to 384000. |
| `nextTrack` | `{"encoded": "...", "userData": {...}}`, the track to start when the current one ends. `{"encoded": null}` clears it. |

When a new `track` arrives while another is playing and `crossfadeMs` is above 0, the old
track fades out under the new one once the new one has audio.

When `nextTrack` is set, jade opens it ten seconds ahead and starts it by itself, either
`crossfadeMs` before the current track ends or directly at its end. The client receives
`TrackEndEvent` with reason `replaced`, then `TrackStartEvent`, and should then send the track
that follows. A new `track` or a stop clears `nextTrack` unless the same request sets it.

With `crossfadeMs` at 0, tracks play in full and the gap between them is under 20 ms.

### Placing the fade

With crossfade on, jade measures both tracks and fits the fade to the music:

- The fade ends at the last moment within 20 dB of the outgoing track's loud part, found in
  its final 20 seconds, instead of at the end of the file.
- The incoming track starts at its first frame above -50 dB, skipping up to 10 seconds of
  silence.
- Below 200 Hz the two tracks swap between 30% and 70% of the fade, so that two basslines
  do not overlap for long. Everything above crosses over the whole fade.

jade does not match tempo or key, and does not level loudness between tracks.

## When audio is re-encoded

Tracks that are already Opus in 20 ms packets are sent to Discord as they are. That covers
most YouTube audio, and so most Spotify and Apple Music tracks. jade encodes only:

- the seconds of a crossfade,
- players with filters on or a volume other than 100,
- sources in another format, such as MP3, AAC or FLAC.

Encoded audio is 256 kbps, or the `bitrate` of the player, with the encoder at its highest
effort. `encoded_per_min` in the stats line shows how many frames were encoded.

## End time

`endTime` ends the loaded track at that position with reason `finished`, or starts `nextTrack`
there. A crossfade is placed so that it finishes at the end time.

## Lyrics

| Route | Returns |
|---|---|
| `GET /v4/sessions/{session}/players/{guild}/track/lyrics` | Lyrics of the loaded track |
| `GET /v4/lyrics?track={encoded}` | Lyrics of any track |

Both answer with the LavaLyrics object, or 204 when nothing was found. Lyrics come from
[LRCLIB](https://lrclib.net), which receives the title and artist of the track. It is contacted
only when one of these routes is called.

## Motion covers

`GET /v4/motion?title={title}&artist={artist}` returns `{"url": "..."}` with the looping square
video Apple Music shows for some albums, an MP4, or 204 when there is none.
