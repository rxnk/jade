//! Reads a remote file as if it were local. Seeks and dropped connections turn into new range
//! requests.

use std::{
    io::{self, Cursor, Read, Seek, SeekFrom},
    time::Duration,
};

use reqwest::{
    Client, Response, StatusCode,
    header::{ACCEPT_RANGES, CONTENT_RANGE, HeaderMap, RANGE},
};
use symphonia::core::io::MediaSource;
use tokio::runtime::Handle;

const ATTEMPTS: usize = 3;
const RETRY_AFTER: Duration = Duration::from_millis(250);
const PIECE_TIMEOUT: Duration = Duration::from_secs(15);
/// Skip ahead this far by reading, it's faster than a new request.
const READ_THROUGH: u64 = 256 * 1024;
/// How much we keep for seeking back. Video files interleave up to a second of audio and video, so
/// the reader keeps jumping between them.
const MAX_REACH: u64 = 8 * 1024 * 1024;

pub struct Ranged {
    client: Client,
    url: String,
    headers: HeaderMap,
    /// The decoder thread has no runtime of its own.
    runtime: Handle,
    len: Option<u64>,
    seekable: bool,
    /// Offset of the next byte.
    at: u64,
    /// `None` after a seek or a break.
    body: Option<Response>,
    /// Unread data, with at least `reach` bytes of already read data in front.
    piece: Cursor<Vec<u8>>,
    /// Stays 0 until something seeks back, so audio-only files keep nothing.
    reach: u64,
}

impl Ranged {
    /// Pass `len` if you know it. Every request then has a range, and without one YouTube throttles to
    /// below playback speed.
    pub async fn open(client: Client, url: String, headers: HeaderMap, len: Option<u64>) -> Result<Ranged, String> {
        let (runtime, piece) = (Handle::current(), Cursor::default());
        let mut ranged =
            Ranged { client, url, headers, runtime, len, seekable: false, at: 0, body: None, piece, reach: 0 };
        let response = ranged.request().await?;
        let total = response.headers().get(CONTENT_RANGE).and_then(|value| value.to_str().ok());
        let total = total.and_then(|range| range.rsplit_once('/')?.1.parse().ok());
        ranged.len = ranged.len.or(total).or(response.content_length());
        let ranges = response.headers().get(ACCEPT_RANGES).and_then(|value| value.to_str().ok());
        // Discord's CDN sends "bytes, bytes"
        let ranges = ranges.is_some_and(|units| units.split(',').any(|unit| unit.trim() == "bytes"));
        ranged.seekable = ranged.len.is_some() && (ranges || response.status() == StatusCode::PARTIAL_CONTENT);
        ranged.body = Some(response);
        Ok(ranged)
    }

    /// Peek at the first bytes to detect the format. Only right after opening.
    pub async fn head(&mut self) -> Result<&[u8], String> {
        if self.piece.get_ref().is_empty()
            && let Some(piece) = self.more().await?
        {
            self.piece = Cursor::new(piece);
        }
        Ok(self.piece.get_ref())
    }

    pub fn start_to_end(mut self) -> Ranged {
        self.seekable = false;
        self
    }

    /// Without a length there's no range either, so a dropped connection starts over. Right for live
    /// streams.
    async fn request(&self) -> Result<Response, String> {
        let mut request = self.client.get(&self.url).headers(self.headers.clone());
        if let Some(len) = self.len {
            request = request.header(RANGE, format!("bytes={}-{}", self.at, len.saturating_sub(1)));
        }
        let sent = tokio::time::timeout(PIECE_TIMEOUT, request.send()).await;
        // reqwest hides the actual reason in the source chain
        let whole = |e: reqwest::Error| {
            let mut said = e.to_string();
            let mut under = std::error::Error::source(&e);
            while let Some(cause) = under {
                said = format!("{said}: {cause}");
                under = cause.source();
            }
            said
        };
        let response = sent.map_err(|_| "timed out".to_string())?.map_err(whole)?;
        let status = response.status();
        if !status.is_success() {
            return Err(format!("HTTP {status}"));
        }
        if self.len.is_some() && self.at > 0 && status != StatusCode::PARTIAL_CONTENT {
            return Err("the server sent the whole file, not the part asked for".to_string());
        }
        Ok(response)
    }

    /// Add a chunk and drop what's too far back to need.
    fn keep(&mut self, piece: Vec<u8>) {
        let (read, reach) = (self.piece.position(), self.reach);
        // wait until there's twice as much, to avoid moving memory for every chunk
        let gone = if read > 2 * reach { read - reach } else { 0 };
        let held = self.piece.get_mut();
        held.drain(..gone as usize);
        held.extend(piece);
        self.piece.set_position(read - gone);
    }

    /// `None` at the end of the body.
    async fn more(&mut self) -> Result<Option<Vec<u8>>, String> {
        if self.body.is_none() {
            self.body = Some(self.request().await?);
        }
        let Some(body) = self.body.as_mut() else { return Ok(None) };
        let piece = tokio::time::timeout(PIECE_TIMEOUT, body.chunk()).await;
        let piece = piece.map_err(|_| "timed out".to_string())?.map_err(|e| e.to_string())?;
        Ok(piece.map(|bytes| bytes.to_vec()))
    }
}

impl Read for Ranged {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let mut failed = 0;
        loop {
            let read = self.piece.read(buffer)?;
            self.at += read as u64;
            if read > 0 || buffer.is_empty() || self.len.is_some_and(|len| self.at >= len) {
                return Ok(read);
            }
            let runtime = self.runtime.clone();
            match runtime.block_on(self.more()) {
                Ok(Some(piece)) => self.keep(piece),
                // without a length, the end of the body is the end of the file
                Ok(None) if self.len.is_none() => return Ok(0),
                broke => {
                    failed += 1;
                    self.body = None;
                    if failed == ATTEMPTS {
                        let cause = broke.err().unwrap_or_else(|| "the connection closed early".to_string());
                        return Err(io::Error::other(format!("at byte {}: {cause}", self.at)));
                    }
                    std::thread::sleep(RETRY_AFTER);
                }
            }
        }
    }
}

impl Seek for Ranged {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        if !self.seekable {
            return Err(io::Error::new(io::ErrorKind::Unsupported, "this server does not serve parts of a file"));
        }
        let target = match to {
            SeekFrom::Start(at) => Some(at),
            SeekFrom::Current(by) => self.at.checked_add_signed(by),
            SeekFrom::End(by) => self.len.and_then(|len| len.checked_add_signed(by)),
        };
        let target = target.ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "before the file's start"))?;
        let piece_start = self.at - self.piece.position();
        let piece_end = piece_start + self.piece.get_ref().len() as u64;
        if (piece_start..=piece_end).contains(&target) {
            self.piece.set_position(target - piece_start);
            self.at = target;
        } else if self.body.is_some() && target > self.at && target - self.at <= READ_THROUGH.max(self.reach) {
            let ahead = target - self.at;
            io::copy(&mut self.by_ref().take(ahead), &mut io::sink())?;
        } else {
            let back = self.at.saturating_sub(target);
            if back <= MAX_REACH {
                self.reach = self.reach.max(2 * back).min(MAX_REACH);
            }
            self.body = None;
            self.piece = Cursor::default();
            self.at = target;
        }
        Ok(self.at)
    }
}

impl MediaSource for Ranged {
    fn is_seekable(&self) -> bool {
        self.seekable
    }

    fn byte_len(&self) -> Option<u64> {
        self.len
    }
}
