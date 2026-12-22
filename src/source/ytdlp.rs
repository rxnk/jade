//! Runs yt-dlp for videos the fast path can't get.

use std::{
    path::PathBuf,
    process::Stdio,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use serde_json::Value;
use tokio::{process::Command, sync::Semaphore};

use super::{Failure, Severity, Stream};

/// More at once would just hit YouTube's limits.
const AT_ONCE: usize = 4;

pub struct YtDlp {
    path: PathBuf,
    cookies: Option<PathBuf>,
    timeout: Duration,
    running: Semaphore,
}

impl YtDlp {
    pub fn new(path: PathBuf, cookies: Option<PathBuf>) -> YtDlp {
        YtDlp { path, cookies, timeout: Duration::from_secs(20), running: Semaphore::new(AT_ONCE) }
    }

    #[cfg(all(test, unix))]
    pub fn with_timeout(mut self, timeout: Duration) -> YtDlp {
        self.timeout = timeout;
        self
    }

    pub async fn stream(&self, url: &str) -> Result<Stream, Failure> {
        let failed = |cause: String| Failure::new(Severity::Suspicious, "yt-dlp could not resolve the stream", cause);
        let _permit = self.running.acquire().await.map_err(|e| failed(e.to_string()))?;

        let mut command = Command::new(&self.path);
        command.args(["-J", "--no-playlist", "-f", "bestaudio[acodec=opus]/bestaudio"]);
        if let Some(cookies) = &self.cookies {
            command.arg("--cookies").arg(cookies);
        }
        // so a URL can't be taken for an option
        command.arg("--").arg(url);
        command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);

        let mut tries = 0;
        let child = loop {
            match command.spawn() {
                Ok(child) => break child,
                // "Text file busy", yt-dlp is updating itself
                Err(e) if e.raw_os_error() == Some(26) && tries < 5 => {
                    tries += 1;
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                Err(e) => {
                    return Err(Failure::new(
                        Severity::Suspicious,
                        "yt-dlp is not installed or cannot be run",
                        e.to_string(),
                    ));
                }
            }
        };
        // dropping the future kills the child
        let output = match tokio::time::timeout(self.timeout, child.wait_with_output()).await {
            Ok(Ok(output)) => output,
            Ok(Err(e)) => return Err(failed(e.to_string())),
            Err(_) => return Err(failed(format!("timed out after {:?}", self.timeout))),
        };
        if !output.status.success() {
            let said = String::from_utf8_lossy(&output.stderr);
            let last = said.lines().rev().find(|line| !line.trim().is_empty()).unwrap_or("no message");
            return Err(failed(format!("{}: {last}", output.status)));
        }
        parse(&output.stdout)
    }
}

pub fn parse(output: &[u8]) -> Result<Stream, Failure> {
    let unreadable =
        |cause: &str| Failure::new(Severity::Suspicious, "yt-dlp printed something jade cannot read", cause);
    let value: Value = serde_json::from_slice(output).map_err(|e| unreadable(&e.to_string()))?;
    let url = value["url"].as_str().filter(|url| url.starts_with("http")).ok_or_else(|| unreadable("no url"))?;
    let headers = value["http_headers"].as_object().into_iter().flatten();
    Ok(Stream {
        url: url.to_string(),
        headers: headers.filter_map(|(name, value)| Some((name.clone(), value.as_str()?.to_string()))).collect(),
        // YouTube has the size in the URL as `clen`
        length: value["filesize"].as_u64().or_else(|| number_in(url, "clen=")),
        expires_at: expires_at(url),
        public_only: false,
    })
}

fn number_in(url: &str, name: &str) -> Option<u64> {
    url.split(['?', '&']).find_map(|pair| pair.strip_prefix(name)).and_then(|v| v.parse().ok())
}

/// From `expire=` in the URL, or an hour from now.
pub fn expires_at(url: &str) -> Instant {
    let expire = number_in(url, "expire=");
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    Instant::now() + Duration::from_secs(expire.map_or(3600, |at| at.saturating_sub(now)))
}

// the fake yt-dlp is a shell script
#[cfg(all(test, unix))]
pub(crate) mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn fixture() -> String {
        format!("{}/tests/fixtures/ytdlp/video.json", env!("CARGO_MANIFEST_DIR"))
    }

    /// Each test needs its own file name.
    pub fn script(name: &str, body: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("jade-fake-ytdlp-{}-{name}", std::process::id()));
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    #[test]
    fn parses_the_url_headers_and_expiry() {
        let stream = parse(&std::fs::read(fixture()).unwrap()).unwrap();
        assert!(stream.url.starts_with("https://") && stream.url.contains("googlevideo.com/videoplayback"));
        assert!(stream.headers.iter().any(|(name, value)| name == "User-Agent" && value.starts_with("Mozilla/")));
        // this one has no `filesize`, so it's from `clen`
        assert_eq!(stream.length, Some(3_433_755));
    }

    #[test]
    fn the_length_is_the_filesize_when_ytdlp_gives_one() {
        assert_eq!(parse(br#"{"url": "https://x/y?clen=5", "filesize": 77}"#).unwrap().length, Some(77));
        assert_eq!(parse(br#"{"url": "https://x/y"}"#).unwrap().length, None);
    }

    #[test]
    fn expiry_comes_from_the_url_or_defaults_to_an_hour() {
        let soon = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() + 600;
        let left = |url: &str| expires_at(url).duration_since(Instant::now()).as_secs();
        assert!((590..=600).contains(&left(&format!("https://x/y?a=1&expire={soon}&b=2"))));
        assert!((3590..=3600).contains(&left("https://x/y?a=1")));
        assert!((3590..=3600).contains(&left("https://x/y?expire=nope")));
        assert_eq!(left("https://x/y?expire=5"), 0);
    }

    #[test]
    fn output_that_is_not_a_stream_is_a_failure() {
        for body in ["", "not json", "{}", r#"{"url": 5}"#, r#"{"url": "ftp://x/y"}"#] {
            assert_eq!(parse(body.as_bytes()).unwrap_err().severity, Severity::Suspicious, "{body:?}");
        }
    }

    #[tokio::test]
    async fn runs_the_program_and_returns_its_stream() {
        let ytdlp = YtDlp::new(script("ok", &format!("cat {}", fixture())), None);
        assert!(
            ytdlp.stream("https://www.youtube.com/watch?v=dQw4w9WgXcQ").await.unwrap().url.contains("videoplayback")
        );
    }

    #[tokio::test]
    async fn the_url_is_passed_after_a_double_dash_with_the_cookies_file() {
        let seen = std::env::temp_dir().join(format!("jade-fake-ytdlp-{}-args", std::process::id()));
        let program = script("args", &format!("printf '%s\\n' \"$@\" > {}\ncat {}", seen.display(), fixture()));
        let ytdlp = YtDlp::new(program, Some(PathBuf::from("/etc/cookies.txt")));
        ytdlp.stream("--exec=evil").await.unwrap();
        let args: Vec<String> = std::fs::read_to_string(&seen).unwrap().lines().map(str::to_string).collect();
        assert_eq!(
            args,
            [
                "-J",
                "--no-playlist",
                "-f",
                "bestaudio[acodec=opus]/bestaudio",
                "--cookies",
                "/etc/cookies.txt",
                "--",
                "--exec=evil"
            ]
        );
    }

    #[tokio::test]
    async fn a_failing_run_reports_what_the_program_said() {
        let ytdlp = YtDlp::new(script("fail", "echo 'ERROR: [youtube] abc: Video unavailable' >&2; exit 1"), None);
        let failure = ytdlp.stream("https://x").await.unwrap_err();
        assert_eq!(failure.severity, Severity::Suspicious);
        assert!(failure.cause.contains("Video unavailable"), "{failure:?}");
    }

    #[tokio::test]
    async fn a_missing_program_is_a_failure() {
        let failure = YtDlp::new(PathBuf::from("/nonexistent/yt-dlp"), None).stream("https://x").await.unwrap_err();
        assert!(failure.message.contains("yt-dlp"), "{failure:?}");
    }

    #[tokio::test]
    async fn a_run_that_hangs_is_stopped_at_the_timeout() {
        let marker = std::env::temp_dir().join(format!("jade-fake-ytdlp-{}-alive", std::process::id()));
        let _ = std::fs::remove_file(&marker);
        // `exec`, so killing the child kills the sleep
        let program =
            script("hang", &format!("trap 'exit' TERM; (sleep 1; touch {}) & exec sleep 30", marker.display()));
        let ytdlp = YtDlp::new(program, None).with_timeout(Duration::from_millis(200));
        let started = Instant::now();
        let failure = ytdlp.stream("https://x").await.unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(2), "took {:?}", started.elapsed());
        assert!(failure.cause.contains("timed out"), "{failure:?}");
    }
}
