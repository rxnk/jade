//! Decodes files from user links in a process of their own. A broken or hostile file can then only
//! take down its own track, and can't use more than `MEMORY_LIMIT`.
//!
//! The worker is jade itself, started with `ARGUMENT`. It gets a `Job` on stdin and answers on
//! stdout with messages: a kind, the length, then the content.

use std::{
    io::{Read, Write},
    path::PathBuf,
    process::Stdio,
    sync::{Arc, atomic::Ordering::Relaxed},
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::{Child, ChildStdout, Command},
    sync::{Semaphore, mpsc},
};

use super::{
    FRAME_LEN, Sound,
    deck::{self, DeckStats, OPEN_TIMEOUT, Opened, Probed},
    ffmpeg,
};
use crate::source::{Failure, Severity, Stream};

pub const ARGUMENT: &str = "--decode-worker";
/// Address space, so a bit more than what it really uses.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
const MEMORY_LIMIT: u64 = 1024 * 1024 * 1024;
/// Links looked at at once. The rest wait their turn.
static PROBES: Semaphore = Semaphore::const_new(16);
/// The worker gives up by itself after `OPEN_TIMEOUT`, this is for one that hangs.
const ANSWER_TIMEOUT: Duration = OPEN_TIMEOUT.saturating_add(Duration::from_secs(5));
const MAX_MESSAGE: usize = 1024 * 1024;

const PROBED: u8 = b'P';
const OPENED: u8 = b'O';
const SOUND: u8 = b'S';
const FAILED: u8 = b'F';
const DONE: u8 = b'D';

/// Busy time, frame count and channels, in front of every frame.
const NUMBERS: usize = 3 * 8;
const SOUND_LEN: usize = NUMBERS + FRAME_LEN * 4;

#[derive(Serialize, Deserialize)]
struct Job {
    probe: bool,
    url: String,
    headers: Vec<(String, String)>,
    length: Option<u64>,
    public_only: bool,
    start_ms: u64,
    ffmpeg: PathBuf,
}

fn stopped(cause: impl ToString) -> Failure {
    Failure::new(Severity::Suspicious, "The decoder for this file stopped", cause.to_string())
}

struct Worker {
    /// Killed when dropped.
    _child: Child,
    output: ChildStdout,
}

impl Worker {
    async fn start(stream: Stream, probe: bool, start_ms: u64) -> Result<Worker, Failure> {
        let mut command = Command::new(program()?);
        command.arg(ARGUMENT).env_remove("JADE_PASSWORD").kill_on_drop(true);
        command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
        let mut child = command.spawn().map_err(stopped)?;
        let (Some(mut input), Some(output)) = (child.stdin.take(), child.stdout.take()) else {
            return Err(stopped("no pipes"));
        };
        let Stream { url, headers, length, public_only, .. } = stream;
        let job = Job { probe, url, headers, length, public_only, start_ms, ffmpeg: ffmpeg::path() };
        input.write_all(&serde_json::to_vec(&job).map_err(stopped)?).await.map_err(stopped)?;
        Ok(Worker { _child: child, output })
    }

    async fn message(&mut self) -> Result<(u8, Vec<u8>), Failure> {
        let kind = self.output.read_u8().await.map_err(stopped)?;
        let length = self.output.read_u32_le().await.map_err(stopped)? as usize;
        if length > MAX_MESSAGE {
            return Err(stopped("its answer is too long"));
        }
        let mut content = vec![0; length];
        self.output.read_exact(&mut content).await.map_err(stopped)?;
        match kind {
            FAILED => Err(read::<Failure>(&content)?),
            kind => Ok((kind, content)),
        }
    }

    async fn first_message(&mut self) -> Result<(u8, Vec<u8>), Failure> {
        tokio::time::timeout(ANSWER_TIMEOUT, self.message()).await.map_err(|_| stopped("timed out"))?
    }
}

fn read<T: DeserializeOwned>(content: &[u8]) -> Result<T, Failure> {
    serde_json::from_slice(content).map_err(stopped)
}

/// jade's own binary. Through `/proc` on Linux, so that it's still there after an update.
fn program() -> Result<PathBuf, Failure> {
    #[cfg(not(test))]
    return if cfg!(target_os = "linux") {
        Ok("/proc/self/exe".into())
    } else {
        std::env::current_exe().map_err(stopped)
    };
    // the tests run in a binary of their own, with jade's a few folders up
    #[cfg(test)]
    {
        let name = format!("jade{}", std::env::consts::EXE_SUFFIX);
        let tests = std::env::current_exe().map_err(stopped)?;
        let jade = tests.ancestors().map(|folder| folder.join(&name)).find(|path| path.is_file());
        jade.ok_or_else(|| stopped("jade is not built, run `cargo test` without `--bin`"))
    }
}

/// `deck::probe` in a worker.
pub async fn probe(stream: Stream) -> Result<Probed, Failure> {
    let _permit = PROBES.acquire().await.map_err(stopped)?;
    let mut worker = Worker::start(stream, true, 0).await?;
    match worker.first_message().await? {
        (PROBED, content) => read(&content),
        _ => Err(stopped("an answer to something else")),
    }
}

/// `deck::run` in a worker.
pub async fn run(
    stream: Stream,
    sender: mpsc::Sender<Result<Sound, Failure>>,
    stats: Arc<DeckStats>,
    start_ms: u64,
    started: Instant,
) {
    let work = async {
        let mut worker = Worker::start(stream, false, start_ms).await?;
        let mut next = worker.first_message().await?;
        loop {
            match next {
                (OPENED, content) => {
                    let opened = Opened { open_ms: started.elapsed().as_millis() as u64, ..read(&content)? };
                    let _ = stats.opened.set(opened);
                }
                (SOUND, content) => {
                    let sound = unpack(&content, &stats).ok_or_else(|| stopped("half a frame"))?;
                    if sender.send(Ok(sound)).await.is_err() {
                        return Ok(());
                    }
                }
                (DONE, _) => return Ok(()),
                _ => return Err(stopped("an answer to something else")),
            }
            next = worker.message().await?;
        }
    };
    tokio::select! {
        result = work => if let Err(failure) = result {
            let _ = sender.send(Err(failure)).await;
        },
        _ = sender.closed() => {}
    }
}

fn pack((frame, packet): &Sound, stats: &DeckStats) -> Vec<u8> {
    let mut content = Vec::with_capacity(SOUND_LEN + packet.as_ref().map_or(0, Vec::len));
    for number in [&stats.busy_us, &stats.frames, &stats.channels] {
        content.extend(number.load(Relaxed).to_le_bytes());
    }
    content.extend(frame.iter().flat_map(|sample| sample.to_le_bytes()));
    content.extend(packet.iter().flatten());
    content
}

fn unpack(content: &[u8], stats: &DeckStats) -> Option<Sound> {
    let (numbers, rest) = content.split_at_checked(NUMBERS)?;
    let (samples, packet) = rest.split_at_checked(FRAME_LEN * 4)?;
    for (number, bytes) in [&stats.busy_us, &stats.frames, &stats.channels].iter().zip(numbers.as_chunks().0) {
        number.store(u64::from_le_bytes(*bytes), Relaxed);
    }
    let mut frame = [0.0; FRAME_LEN];
    for (sample, bytes) in frame.iter_mut().zip(samples.as_chunks().0) {
        *sample = f32::from_le_bytes(*bytes);
    }
    Some((frame, (!packet.is_empty()).then(|| packet.to_vec())))
}

/// The worker's side: do one job and exit.
pub fn main() -> ! {
    limit_memory();
    let done = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().map(work);
    // without waiting for threads that may be stuck in a file
    std::process::exit(if matches!(done, Ok(Some(()))) { 0 } else { 1 })
}

fn limit_memory() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        let limit = libc::rlimit { rlim_cur: MEMORY_LIMIT, rlim_max: MEMORY_LIMIT };
        // SAFETY: only reads `limit`.
        if unsafe { libc::setrlimit(libc::RLIMIT_AS, &limit) } != 0 {
            std::process::exit(1);
        }
    }
}

fn say(kind: u8, content: &[u8]) -> Option<()> {
    let mut out = std::io::stdout().lock();
    out.write_all(&[kind]).ok()?;
    out.write_all(&(content.len() as u32).to_le_bytes()).ok()?;
    out.write_all(content).ok()?;
    out.flush().ok()
}

fn say_json(kind: u8, content: &impl Serialize) -> Option<()> {
    say(kind, &serde_json::to_vec(content).ok()?)
}

fn work(runtime: tokio::runtime::Runtime) -> Option<()> {
    let mut job = Vec::new();
    std::io::stdin().read_to_end(&mut job).ok()?;
    let Job { probe, url, headers, length, public_only, start_ms, ffmpeg } = serde_json::from_slice(&job).ok()?;
    ffmpeg::set_path(ffmpeg);
    let stream = Stream { url, headers, length, expires_at: Instant::now(), public_only };
    if probe {
        return match runtime.block_on(deck::probe_here(stream)) {
            Ok(probed) => say_json(PROBED, &probed),
            Err(failure) => say_json(FAILED, &failure),
        };
    }
    let (sender, mut sounds) = mpsc::channel(8);
    let stats = Arc::new(DeckStats::default());
    runtime.spawn(deck::run(stream, sender, stats.clone(), start_ms, Instant::now()));
    let mut told = false;
    while let Some(sound) = sounds.blocking_recv() {
        if !told && let Some(opened) = stats.opened.get() {
            say_json(OPENED, opened)?;
            told = true;
        }
        match sound {
            Ok(sound) => say(SOUND, &pack(&sound, &stats))?,
            Err(failure) => return say_json(FAILED, &failure),
        }
    }
    say(DONE, &[])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{audio::deck::tests::serve, source::tests::stream};

    async fn all(mut sounds: mpsc::Receiver<Result<Sound, Failure>>) -> Vec<Sound> {
        let mut all = Vec::new();
        while let Some(sound) = sounds.recv().await {
            all.push(sound.unwrap());
        }
        all
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_worker_gives_the_same_audio_as_decoding_here() {
        let (base, _) = serve().await;
        let mut files = vec![("tone.webm", 0), ("tone.m4a", 1000), ("tone.flac", 0), ("tone-video.mp4", 0)];
        if std::process::Command::new("ffmpeg").arg("-version").output().is_ok() {
            files.push(("tone-surround.mp4", 0));
        }
        for (name, start_ms) in files {
            let stream = || stream(&format!("{base}/full/{name}"));
            let (here, there) = (Arc::new(DeckStats::default()), Arc::new(DeckStats::default()));
            let (sender, sounds) = mpsc::channel(500);
            tokio::spawn(deck::run(stream(), sender, here.clone(), start_ms, Instant::now()));
            let expected = all(sounds).await;
            let (sender, sounds) = mpsc::channel(500);
            tokio::spawn(run(stream(), sender, there.clone(), start_ms, Instant::now()));
            assert!(expected.len() > 40 && all(sounds).await == expected, "{name}");
            let found = |stats: &DeckStats| {
                let opened = stats.opened.get().unwrap();
                (opened.codec.clone(), opened.sample_rate, stats.channels.load(Relaxed))
            };
            assert_eq!(found(&here), found(&there), "{name}");

            let probed = probe(stream()).await.unwrap();
            assert_eq!(probed.length_ms, deck::probe_here(stream()).await.unwrap().length_ms, "{name}");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn failures_come_back_as_they_were() {
        let (base, _) = serve().await;
        let gone = || stream(&format!("{base}/full/missing.mp3"));
        assert_eq!(probe(gone()).await.unwrap_err(), deck::probe_here(gone()).await.unwrap_err());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_worker_that_dies_only_fails_its_own_track() {
        let (base, _) = serve().await;
        let mut worker = Worker::start(stream(&format!("{base}/full/tone.flac")), false, 0).await.unwrap();
        worker.first_message().await.unwrap();
        worker._child.start_kill().unwrap();
        let failure = loop {
            if let Err(failure) = worker.message().await {
                break failure;
            }
        };
        assert_eq!(failure.message, "The decoder for this file stopped");
    }

    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_worker_has_a_memory_limit() {
        let (base, _) = serve().await;
        let mut worker = Worker::start(stream(&format!("{base}/full/tone.flac")), false, 0).await.unwrap();
        worker.first_message().await.unwrap();
        let limits = std::fs::read_to_string(format!("/proc/{}/limits", worker._child.id().unwrap())).unwrap();
        let limit = limits.lines().find(|line| line.starts_with("Max address space")).unwrap();
        assert!(limit.contains(&MEMORY_LIMIT.to_string()), "{limit}");
    }
}
