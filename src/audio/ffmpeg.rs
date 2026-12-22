//! Runs ffmpeg for audio we can't decode: surround AAC, AC-3, E-AC-3 and DTS. Optional.
//!
//! ffmpeg never gets the real URL. It reads from a local relay that does the fetching, so user
//! links still can't reach private addresses.

use std::{
    io::{self, Read, Seek, SeekFrom},
    path::PathBuf,
    process::{Child, ChildStdout, Command, Stdio},
    sync::{Arc, OnceLock},
};

use axum::{
    Router,
    body::Body,
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use symphonia::core::io::MediaSource;
use tokio::task::AbortHandle;

use crate::source::{Stream, client_for};

static PATH: OnceLock<PathBuf> = OnceLock::new();

/// Defaults to whatever is on the PATH.
pub fn set_path(path: PathBuf) {
    let _ = PATH.set(path);
}

pub fn path() -> PathBuf {
    PATH.get().cloned().unwrap_or_else(|| "ffmpeg".into())
}

/// Formats we hand over. No playlists, those would let ffmpeg fetch URLs on its own.
pub fn may_read(container: &str) -> bool {
    matches!(container, "mp4" | "matroska/webm")
}
const FORMATS: &str = "mov,mp4,m4a,3gp,3g2,mj2,matroska,webm";

/// Serves one file on localhost under a random path until dropped.
struct Relay {
    url: String,
    server: AbortHandle,
}

impl Drop for Relay {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl Relay {
    async fn new(stream: Stream) -> Result<Relay, String> {
        let client = client_for(&stream)?;
        let from = Arc::new((client, stream));
        let pass = move |asked: HeaderMap| async move {
            let (client, stream) = &*from;
            let mut request = client.get(&stream.url);
            for (name, value) in &stream.headers {
                request = request.header(name, value);
            }
            if let Some(range) = asked.get(header::RANGE) {
                request = request.header(header::RANGE, range);
            }
            let Ok(answer) = request.send().await else { return StatusCode::BAD_GATEWAY.into_response() };
            let mut response = Response::builder().status(answer.status());
            for name in [header::CONTENT_LENGTH, header::CONTENT_RANGE, header::ACCEPT_RANGES] {
                if let Some(value) = answer.headers().get(&name) {
                    response = response.header(name, value);
                }
            }
            let body = Body::from_stream(answer.bytes_stream());
            response.body(body).unwrap_or_else(|_| StatusCode::BAD_GATEWAY.into_response())
        };
        let path = format!("/{:032x}", rand::random::<u128>());
        let app = Router::new().route(&path, get(pass));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.map_err(|e| e.to_string())?;
        let address = listener.local_addr().map_err(|e| e.to_string())?;
        let server = tokio::spawn(async move { axum::serve(listener, app).await }).abort_handle();
        Ok(Relay { url: format!("http://{address}{path}"), server })
    }

    fn ffmpeg(&self, start_ms: u64) -> Command {
        let mut command = Command::new(path());
        // few threads, because it shares the worker's memory limit
        command.args([
            "-nostdin",
            "-hide_banner",
            "-threads",
            "2",
            "-protocol_whitelist",
            "http,tcp",
            "-format_whitelist",
            FORMATS,
        ]);
        if start_ms > 0 {
            command.args(["-ss", &format!("{:.3}", start_ms as f64 / 1000.0)]);
        }
        command.args(["-i", &self.url]).stdin(Stdio::null());
        command
    }
}

/// ffmpeg's output as WAV. Dropping it kills ffmpeg.
struct Pipe {
    child: Child,
    sound: ChildStdout,
    _relay: Relay,
}

impl Drop for Pipe {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Read for Pipe {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.sound.read(buffer)
    }
}

impl Seek for Pipe {
    fn seek(&mut self, _: SeekFrom) -> io::Result<u64> {
        Err(io::Error::new(io::ErrorKind::Unsupported, "ffmpeg's output is read from start to end"))
    }
}

impl MediaSource for Pipe {
    fn is_seekable(&self) -> bool {
        false
    }

    fn byte_len(&self) -> Option<u64> {
        None
    }
}

/// Decode the first audio track to 48 kHz stereo, starting at `start_ms`.
pub async fn open(stream: Stream, start_ms: u64) -> Result<Box<dyn MediaSource>, String> {
    let relay = Relay::new(stream).await?;
    let mut command = relay.ffmpeg(start_ms);
    command.args(["-v", "error", "-map", "0:a:0", "-ac", "2", "-ar", "48000", "-c:a", "pcm_s16le", "-f", "wav", "-"]);
    let started = command.stdout(Stdio::piped()).stderr(Stdio::null()).spawn();
    let mut child = started.map_err(|e| format!("ffmpeg could not be started: {e}"))?;
    let sound = child.stdout.take().ok_or("ffmpeg has no output")?;
    Ok(Box::new(Pipe { child, sound, _relay: relay }))
}

/// Whether there's audio in the file, and its length in ms if known.
pub async fn probe(stream: Stream) -> Result<Option<u64>, String> {
    let relay = Relay::new(stream).await?;
    // with no output file, ffmpeg prints the file info and exits
    let mut command = tokio::process::Command::from(relay.ffmpeg(0));
    let said = command.stdout(Stdio::null()).kill_on_drop(true).output().await;
    let said = said.map_err(|e| format!("ffmpeg could not be started: {e}"))?;
    let said = String::from_utf8_lossy(&said.stderr);
    if !said.lines().any(|line| line.trim_start().starts_with("Stream #") && line.contains("Audio:")) {
        return Err("ffmpeg finds no sound in it either".to_string());
    }
    Ok(length_in(&said))
}

/// Parses `Duration: 00:03:34.05`.
fn length_in(said: &str) -> Option<u64> {
    let time = said.split_once("Duration: ")?.1.split(',').next()?;
    let mut seconds = 0.0;
    for part in time.trim().split(':') {
        seconds = seconds * 60.0 + part.parse::<f64>().ok()?;
    }
    Some((seconds * 1000.0) as u64).filter(|length| *length > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_length_is_read_from_what_ffmpeg_says() {
        assert_eq!(length_in("Input #0\n  Duration: 01:03:34.50, start: 0.0, bitrate"), Some(3_814_500));
        assert_eq!((length_in("Duration: N/A, start"), length_in("")), (None, None));
    }
}
