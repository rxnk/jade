# jade

```text
       ▄█ ▀█████▓▓▓▄  ▀█████▓▓▓▓▄  ▄████▓▓▓▀
     ▄▓██   ▀     ▓▓▓   ▀ ▄   ▀▓▓▒ █▓▓   ▀
      ▒▓▓  ▄░ ▄   ▒▒░   ██▓    ▒▒░ ▓▒▒
       ░▒    ▀░░░       ▓▓▒    ░ ░ ▒░░░
      ▒░░ ░░▒  ▀  ░░▒   ▒░     ░░▒ ░░▒
     ▄▓▒▒ ▒▒▓    ▄▒▒▓  ▄░▒▓    ▒▒▓ ▒▒▓   ▄
▀▓▓▓▓▓▓▀  ▀▓▓     ▀▓▓   ▀▓▓ ▀▓▓▓▓▀  ▀▓▓▓▓▓▓▄
  ▀         ▀       ▀     ▀   ▀
```

![Lavalink v4](https://img.shields.io/badge/Lavalink-v4-2f6f5e)
![Rust 2024](https://img.shields.io/badge/Rust-2024-2f6f5e)
![Platforms](https://img.shields.io/badge/platform-Linux%20%7C%20Windows-2f6f5e)
[![License](https://img.shields.io/badge/license-source--available-2f6f5e)](LICENSE)

A Lavalink v4 compatible audio node for Discord bots, written in Rust.

Point an existing Lavalink v4 client at jade and it keeps working: same routes, same JSON,
same events, same encoded tracks. jade ships as a single binary with no JVM, sends Opus
audio to Discord without re-encoding it, and adds crossfade and gapless playback.

[Performance](#performance) · [Sources](#sources) · [Quick start](#quick-start) ·
[Configuration](#configuration) · [Limitations](#limitations) · [License](#license)

## Performance

Measured on a production node serving live Discord voice channels.

| | Median | 95th percentile |
|---|--:|--:|
| Play request to first audio | 90 ms | 728 ms |
| Seek to audio at the new position | 97 ms | 235 ms |
| YouTube search | 397 ms | 825 ms |

| | |
|---|--:|
| Tracks that ran out of audio while playing | 0 of 59 |
| Voice frames replaced by silence | 0.06% |
| CPU per track, Opus passed through | 1.5% of one core |
| CPU per track, re-encoded | 4.6% of one core |
| Memory while playing, up to 5 players | 33 MB median, 48 MB peak |
| Memory, idle after start | 17 MB |
| Start to accepting connections | 7 ms |
| Binary, libopus included | 23 MB |

<details>

Search and start times include the response time of YouTube and the other services, and some
stream URLs were already cached. jade logs these numbers itself, so you can check them on your
own node: see [docs/operations.md](docs/operations.md).

</details>

## Sources

| Source | Search | Links |
|---|---|---|
| YouTube | `ytsearch:` | videos, live streams, playlists, mixes |
| YouTube Music | `ytmsearch:` | videos, playlists |
| Spotify | `spsearch:` | tracks, albums, playlists, artists |
| Apple Music | `amsearch:` | songs, albums, playlists, artists |
| Deezer | `dzsearch:` | tracks, albums, playlists, artists, share links |
| Tidal | | tracks |
| SoundCloud | `scsearch:` | tracks, sets, share links |
| HTTP | | MP3, AAC, Ogg, FLAC, WAV, MP4, MOV, WebM and radio streams |

Spotify, Apple Music, Deezer and Tidal supply track details, not audio. As with LavaSrc, those
tracks are played from their match on YouTube, by ISRC first and then by title, artist and
length. If YouTube will not play a match, the next one is tried. SoundCloud tracks that are
only offered encrypted are played the same way.

## Playback

- All ten Lavalink filters plus bass and treble shelves, reverb and a through-the-wall muffle, with a limiter so that a boost does not clip.
- Crossfade that finds where the sound of a track really ends, and gapless queues.
- Seeking without a break in the audio, and `endTime`.
- Lyrics with timestamps, in the format of the LavaLyrics plugin.
- 256 kbps Opus at the highest encoder effort whenever audio has to be re-encoded.
- Discord's DAVE end-to-end encryption, through [songbird](https://github.com/serenity-rs/songbird).

Filters, crossfade and lyrics are described in [docs/playback.md](docs/playback.md).

## Quick start

You need a current stable [Rust toolchain](https://rustup.rs), a C compiler and CMake. On Debian
or Ubuntu:

```sh
sudo apt install build-essential cmake pkg-config libopus-dev
git clone https://github.com/rxnk/jade
cd jade
cargo build --release
JADE_PASSWORD=change-me ./target/release/jade
```

On Windows, install the Visual Studio Build Tools with the C++ CMake component, then run
`cargo build --release` with `LIBOPUS_STATIC=1` and `LIBOPUS_BUNDLED=1` set.

Then connect your client to port 2333 with that password. With
[wavelink](https://github.com/PythonistaGuild/Wavelink):

```python
node = wavelink.Node(uri="http://127.0.0.1:2333", password="change-me")
await wavelink.Pool.connect(nodes=[node], client=bot)
```

To run the binary on a machine without libopus, build it with
`LIBOPUS_STATIC=1 LIBOPUS_BUNDLED=1`. The target then needs only a glibc at least as new as
the build machine's.

Two optional programs extend what jade can play:

- [yt-dlp](https://github.com/yt-dlp/yt-dlp) is used when YouTube refuses a direct request.
- [ffmpeg](https://ffmpeg.org) decodes surround AAC, AC-3 and DTS in linked videos.

## Configuration

Everything is set through environment variables.

| Variable | Default | Description |
|---|---|---|
| `JADE_PASSWORD` | required | Password clients send in `Authorization` |
| `JADE_ADDRESS` | `0.0.0.0:2333` | Listen address |
| `JADE_HTTP` | `0` | `1` enables plain HTTP links |
| `JADE_SPOTIFY_TOKEN_URL` | none | Token service; required for Spotify |
| `JADE_YTDLP_PATH` | `yt-dlp` | Path to yt-dlp |
| `JADE_YTDLP_COOKIES` | none | Cookies file passed to yt-dlp |
| `JADE_FFMPEG_PATH` | `ffmpeg` | Path to ffmpeg |
| `JADE_UPDATE_INTERVAL_MS` | `5000` | Time between `playerUpdate` messages, at least 250 |
| `JADE_LOG_LEVEL` | `info` | `error`, `warn`, `info`, `debug` or `trace` |
| `JADE_LOG_COLOR` | on | `never`, or `always` to override `NO_COLOR` |
| `JADE_STATS_INTERVAL_SECS` | `60` | Time between stats lines, `0` to disable |

For Spotify, run a token service such as
[spotify-tokener](https://github.com/topi314/spotify-tokener) and set
`JADE_SPOTIFY_TOKEN_URL` to its address, for example `http://127.0.0.1:1337/api/token`.
The other sources need no setup.

jade has no TLS or rate limiting. Keep it on the same machine or private network as your bot.
HTTP links to loopback, private and cloud metadata addresses, or to the server itself, are
refused. Linked files are decoded in a separate process, limited to 1 GB of memory on Linux.

## Limitations

- Age-restricted YouTube videos need a cookies file for yt-dlp when linked directly.
- Tidal albums, playlists and search are not supported.
- Lavalink plugins are Java code and cannot be loaded. Live lyrics events are not sent.
- Outside Linux, the CPU and memory figures in the log and `/v4/stats` read 0.
- macOS is untested.

## Development

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

The test suite runs offline. Tests that contact YouTube and SoundCloud are ignored by default;
run them with `cargo test live_ -- --ignored`, sparingly, since YouTube limits addresses that
download a lot.

| Path | Contents |
|---|---|
| `src/api/` | REST routes, WebSocket and protocol types |
| `src/audio/` | Stream reading, decoding, filters and mixing |
| `src/source/` | One file for each source |
| `src/player.rs`, `src/voice.rs` | Per-guild playback and the voice connection |
| `src/session.rs` | Client sessions and resuming |
| `src/track.rs` | Lavalink's binary track format |
| `src/lyrics.rs` | Lyrics from LRCLIB |
| `vendor/songbird/` | songbird 0.6.1 with a small patch that exposes the voice ping |
| `scripts/` | Fixture recording and a live test bot |

## Contributing

Bug reports and pull requests are welcome. For anything large, open an issue first. Please
include a test with a behavior change and run the three commands above before submitting.

## License

jade is source-available, not open source. Anyone may read it, try it out and work on a
contribution. Using it in your own project is reserved for people who have had a contribution
merged. The full terms are in [LICENSE](LICENSE).
