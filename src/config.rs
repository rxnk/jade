//! Settings from environment variables.

use std::{net::SocketAddr, path::PathBuf, time::Duration};

#[derive(Debug, Clone)]
pub struct Config {
    pub password: String,
    pub address: SocketAddr,
    pub update_interval: Duration,
    pub log_level: String,
    pub ffmpeg_path: PathBuf,
    pub ytdlp_path: PathBuf,
    pub ytdlp_cookies: Option<PathBuf>,
    /// No Spotify without it.
    pub spotify_token_url: Option<String>,
    /// `never`, `always` or unset.
    pub log_color: Option<String>,
    /// `None` turns the stats line off.
    pub stats_interval: Option<Duration>,
    pub http: bool,
}

impl Config {
    /// Takes a lookup function so tests don't need real environment variables.
    pub fn from_env(get: impl Fn(&str) -> Option<String>) -> Result<Config, String> {
        let get = |key: &str| get(key).filter(|v| !v.is_empty());

        let password = get("JADE_PASSWORD").ok_or("JADE_PASSWORD is required")?;
        let address = get("JADE_ADDRESS").unwrap_or_else(|| "0.0.0.0:2333".into());
        let address = address.parse().map_err(|_| format!("JADE_ADDRESS is not host:port: {address}"))?;
        let interval = get("JADE_UPDATE_INTERVAL_MS").unwrap_or_else(|| "5000".into());
        let interval = match interval.parse::<u64>() {
            Ok(ms) if ms >= 250 => Duration::from_millis(ms),
            _ => {
                return Err(format!("JADE_UPDATE_INTERVAL_MS must be a number of at least 250: {interval}"));
            }
        };

        let stats = get("JADE_STATS_INTERVAL_SECS").unwrap_or_else(|| "60".into());
        let stats_interval = match stats.parse::<u64>() {
            Ok(0) => None,
            Ok(seconds) => Some(Duration::from_secs(seconds)),
            Err(_) => {
                return Err(format!("JADE_STATS_INTERVAL_SECS must be a number of seconds, or 0 for none: {stats}"));
            }
        };

        let http = match get("JADE_HTTP").as_deref() {
            None | Some("" | "0" | "false" | "off") => false,
            Some("1" | "true" | "on") => true,
            Some(other) => return Err(format!("JADE_HTTP must be 1 or 0: {other}")),
        };

        Ok(Config {
            password,
            address,
            update_interval: interval,
            log_level: get("JADE_LOG_LEVEL").unwrap_or_else(|| "info".into()),
            ytdlp_path: get("JADE_YTDLP_PATH").unwrap_or_else(|| "yt-dlp".into()).into(),
            ffmpeg_path: get("JADE_FFMPEG_PATH").unwrap_or_else(|| "ffmpeg".into()).into(),
            ytdlp_cookies: get("JADE_YTDLP_COOKIES").map(PathBuf::from),
            spotify_token_url: get("JADE_SPOTIFY_TOKEN_URL"),
            log_color: get("JADE_LOG_COLOR"),
            stats_interval,
            http,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{path::PathBuf, time::Duration};

    #[test]
    fn plain_links_are_off_unless_asked_for() {
        let http = |value| Config::from_env(env(&[("JADE_PASSWORD", "pw"), ("JADE_HTTP", value)])).map(|c| c.http);
        assert!(!Config::from_env(env(&[("JADE_PASSWORD", "pw")])).unwrap().http);
        assert_eq!((http("1"), http("true"), http("on")), (Ok(true), Ok(true), Ok(true)));
        assert_eq!((http("0"), http("false"), http("off")), (Ok(false), Ok(false), Ok(false)));
        assert!(http("maybe").unwrap_err().contains("JADE_HTTP"));
    }

    #[test]
    fn the_spotify_token_service_is_optional() {
        assert_eq!(Config::from_env(env(&[("JADE_PASSWORD", "pw")])).unwrap().spotify_token_url, None);
        let set = env(&[("JADE_PASSWORD", "pw"), ("JADE_SPOTIFY_TOKEN_URL", "http://127.0.0.1:1942/api/token")]);
        assert_eq!(
            Config::from_env(set).unwrap().spotify_token_url.as_deref(),
            Some("http://127.0.0.1:1942/api/token")
        );
    }

    #[test]
    fn stats_are_logged_every_minute_unless_told_otherwise() {
        let stats =
            |value: &str| Config::from_env(env(&[("JADE_PASSWORD", "pw"), ("JADE_STATS_INTERVAL_SECS", value)]));
        assert_eq!(
            Config::from_env(env(&[("JADE_PASSWORD", "pw")])).unwrap().stats_interval,
            Some(Duration::from_secs(60))
        );
        assert_eq!(stats("15").unwrap().stats_interval, Some(Duration::from_secs(15)));
        assert_eq!(stats("0").unwrap().stats_interval, None, "0 turns the line off");
        assert!(stats("often").unwrap_err().contains("JADE_STATS_INTERVAL_SECS"));
    }

    #[test]
    fn log_colour_is_passed_on_as_given() {
        let colour = |value: &str| {
            Config::from_env(env(&[("JADE_PASSWORD", "pw"), ("JADE_LOG_COLOR", value)])).unwrap().log_color
        };
        assert_eq!(Config::from_env(env(&[("JADE_PASSWORD", "pw")])).unwrap().log_color, None);
        assert_eq!(colour("never").as_deref(), Some("never"));
    }

    fn env<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |key| pairs.iter().find(|(k, _)| *k == key).map(|(_, v)| v.to_string())
    }

    #[test]
    fn password_is_required() {
        assert!(Config::from_env(|_| None).unwrap_err().contains("JADE_PASSWORD"));
        assert!(Config::from_env(env(&[("JADE_PASSWORD", "")])).is_err());
    }

    #[test]
    fn defaults() {
        let c = Config::from_env(env(&[("JADE_PASSWORD", "pw")])).unwrap();
        assert_eq!(c.password, "pw");
        assert_eq!(c.address.to_string(), "0.0.0.0:2333");
        assert_eq!(c.update_interval, Duration::from_millis(5000));
        assert_eq!(c.log_level, "info");
        assert_eq!(c.ytdlp_path, PathBuf::from("yt-dlp"));
        assert_eq!(c.ytdlp_cookies, None);
    }

    #[test]
    fn interval_below_250_is_rejected() {
        let err = Config::from_env(env(&[("JADE_PASSWORD", "pw"), ("JADE_UPDATE_INTERVAL_MS", "100")]));
        assert!(err.unwrap_err().contains("JADE_UPDATE_INTERVAL_MS"));
    }

    #[test]
    fn bad_address_is_rejected() {
        let err = Config::from_env(env(&[("JADE_PASSWORD", "pw"), ("JADE_ADDRESS", "nope")]));
        assert!(err.unwrap_err().contains("JADE_ADDRESS"));
    }

    #[test]
    fn overrides_are_read() {
        let c = Config::from_env(env(&[
            ("JADE_PASSWORD", "pw"),
            ("JADE_ADDRESS", "127.0.0.1:9000"),
            ("JADE_UPDATE_INTERVAL_MS", "1000"),
            ("JADE_YTDLP_PATH", "/opt/yt-dlp"),
            ("JADE_YTDLP_COOKIES", "/etc/cookies.txt"),
        ]))
        .unwrap();
        assert_eq!(c.address.port(), 9000);
        assert_eq!(c.update_interval, Duration::from_secs(1));
        assert_eq!(c.ytdlp_path, PathBuf::from("/opt/yt-dlp"));
        assert_eq!(c.ytdlp_cookies, Some(PathBuf::from("/etc/cookies.txt")));
    }
}
