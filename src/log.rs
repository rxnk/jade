//! Log formatting: time, level, module, message, then `key=value` fields.

use std::{
    fmt::{self, Write},
    time::{SystemTime, UNIX_EPOCH},
};

use tracing::{
    Event, Level, Subscriber,
    field::{Field, Visit},
};
use tracing_subscriber::{
    EnvFilter,
    fmt::{FmtContext, FormatEvent, FormatFields, format::Writer},
    registry::LookupSpan,
};

const RESET: &str = "\x1b[0m";
const DIM: &str = "\x1b[2m";
const BOLD: &str = "\x1b[1m";
const CYAN: &str = "\x1b[36m";
/// The banner fades from purple to blue, left to right.
const PURPLE: [f32; 3] = [176.0, 72.0, 255.0];
const BLUE: [f32; 3] = [48.0, 128.0, 255.0];

/// On by default, even without a terminal, so `journalctl` shows colours too.
pub fn wants_colour(setting: Option<&str>, no_color: Option<&str>) -> bool {
    match setting {
        Some("never") => false,
        Some("always") => true,
        _ => no_color.is_none_or(str::is_empty),
    }
}

/// Libraries only log warnings, otherwise `debug` drowns in HTTP/2 frames. The MP4 reader warns
/// about every video track, so it only gets errors.
pub fn init(level: &str, colour: bool) {
    let filter = EnvFilter::new(format!("warn,symphonia_format_isomp4=error,jade={level}"));
    tracing_subscriber::fmt().event_format(Lines { colour }).with_env_filter(filter).init();
}

/// The logo and links printed at startup.
pub fn banner(colour: bool) -> String {
    let (dim, reset) = if colour { (DIM, RESET) } else { ("", "") };
    let mut out = String::from("\n");
    let art = include_str!("banner.txt");
    let width = art.lines().map(|line| line.chars().count()).max().unwrap_or(1) as f32;
    for line in art.lines() {
        for (column, c) in line.chars().enumerate() {
            if colour && c != ' ' {
                let x = column as f32 / width;
                let [r, g, b] = std::array::from_fn(|i| (PURPLE[i] + (BLUE[i] - PURPLE[i]) * x) as u8);
                let _ = write!(out, "\x1b[38;2;{r};{g};{b}m");
            }
            out.push(c);
        }
        let _ = writeln!(out, "{reset}");
    }
    let _ = writeln!(out, "\n  {dim}{}{reset}", env!("CARGO_PKG_REPOSITORY"));
    let _ = writeln!(out, "  {dim}https://discord.gg/mira{reset}\n");
    out
}

struct Lines {
    colour: bool,
}

#[derive(Default)]
struct Line {
    message: String,
    fields: Vec<(&'static str, String)>,
}

impl Line {
    fn put(&mut self, field: &Field, value: String) {
        match field.name() {
            "message" => self.message = value,
            name => self.fields.push((name, value)),
        }
    }
}

impl Visit for Line {
    fn record_str(&mut self, field: &Field, value: &str) {
        self.put(field, value.to_string());
    }

    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        self.put(field, format!("{value:?}"));
    }
}

impl<S, N> FormatEvent<S, N> for Lines
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    N: for<'a> FormatFields<'a> + 'static,
{
    fn format_event(&self, _: &FmtContext<'_, S, N>, mut writer: Writer<'_>, event: &Event<'_>) -> fmt::Result {
        let mut line = Line::default();
        event.record(&mut line);
        let today = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() % 86_400_000;
        let meta = event.metadata();
        writeln!(
            writer,
            "{}",
            render(self.colour, today as u64, *meta.level(), meta.target(), &line.message, &line.fields)
        )
    }
}

/// `today_ms` is the UTC time of day.
pub fn render(
    colour: bool,
    today_ms: u64,
    level: Level,
    target: &str,
    message: &str,
    fields: &[(&str, String)],
) -> String {
    let paint = |code: &str, text: String| if colour { format!("{code}{text}{RESET}") } else { text };
    let (seconds, ms) = (today_ms / 1000, today_ms % 1000);
    let time = format!("{:02}:{:02}:{:02}.{ms:03}", seconds / 3600, seconds / 60 % 60, seconds % 60);
    let (level_colour, loud) = match level {
        Level::ERROR => ("\x1b[1;31m", true),
        Level::WARN => ("\x1b[33m", true),
        Level::INFO => ("\x1b[32m", true),
        Level::DEBUG => ("\x1b[34m", false),
        Level::TRACE => ("\x1b[35m", false),
    };
    let scope = target.rsplit("::").next().unwrap_or(target);
    let mut line = format!(
        "{}  {} {} ",
        paint(DIM, time),
        paint(level_colour, format!("{level:<5}")),
        paint(CYAN, format!("{scope:<10}"))
    );
    line.push_str(&if loud { paint(BOLD, message.to_string()) } else { message.to_string() });
    for (n, (key, value)) in fields.iter().enumerate() {
        line.push_str(if n == 0 && !message.is_empty() {
            "  "
        } else if n == 0 {
            ""
        } else {
            " "
        });
        let quoted = value.is_empty() || value.contains(char::is_whitespace);
        let _ = write!(
            line,
            "{}{}",
            paint(DIM, format!("{key}=")),
            if quoted { format!("\"{value}\"") } else { value.clone() }
        );
    }
    let line = line.trim_end().to_string();
    if colour { line + RESET } else { line }
}

/// `3:33` or `1:02:03`.
pub fn clock(ms: u64) -> String {
    let seconds = ms / 1000;
    match seconds / 3600 {
        0 => format!("{}:{:02}", seconds / 60, seconds % 60),
        hours => format!("{hours}:{:02}:{:02}", seconds / 60 % 60, seconds % 60),
    }
}

pub fn megabytes(bytes: u64) -> String {
    format!("{:.1}MB", bytes as f64 / 1_048_576.0)
}

pub fn percent(share: f64) -> String {
    format!("{:.1}%", share * 100.0)
}

pub fn uptime(seconds: u64) -> String {
    let (days, hours, minutes) = (seconds / 86_400, seconds / 3600 % 24, seconds / 60 % 60);
    match (days, hours, minutes) {
        (0, 0, 0) => format!("{seconds}s"),
        (0, 0, _) => format!("{minutes}m{:02}s", seconds % 60),
        (0, ..) => format!("{hours}h{minutes:02}m"),
        _ => format!("{days}d{hours:02}h"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plain(text: &str) -> String {
        let mut out = String::new();
        let mut rest = text;
        while let Some(start) = rest.find('\x1b') {
            out.push_str(&rest[..start]);
            rest = &rest[start..];
            rest = &rest[rest.find('m').map_or(rest.len(), |end| end + 1)..];
        }
        out + rest
    }

    fn fields() -> Vec<(&'static str, String)> {
        vec![("session", "abc".into()), ("client", "my bot".into()), ("empty", String::new()), ("ms", "12".into())]
    }

    #[test]
    fn a_line_is_time_level_where_what_and_its_details() {
        // 06:57:38.682 into the day.
        let line = render(false, 25_058_682, Level::INFO, "jade::api::ws", "client connected", &fields());
        assert_eq!(
            line,
            r#"06:57:38.682  INFO  ws         client connected  session=abc client="my bot" empty="" ms=12"#
        );
        let line = render(false, 0, Level::WARN, "jade", "no details", &[]);
        assert_eq!(line, "00:00:00.000  WARN  jade       no details");
        let line = render(false, 86_399_999, Level::DEBUG, "jade::source::applemusic", "", &[("a", "1".into())]);
        assert_eq!(line, "23:59:59.999  DEBUG applemusic a=1");
    }

    #[test]
    fn colour_changes_nothing_but_the_colour() {
        for level in [Level::ERROR, Level::WARN, Level::INFO, Level::DEBUG, Level::TRACE] {
            let bare = render(false, 25_058_682, level, "jade::player", "audio started", &fields());
            let coloured = render(true, 25_058_682, level, "jade::player", "audio started", &fields());
            assert_ne!(bare, coloured);
            assert_eq!(plain(&coloured), bare);
            assert!(coloured.ends_with("\x1b[0m"), "the colour is switched off at the end of the line");
        }
        let info = render(true, 0, Level::INFO, "jade", "x", &[]);
        let error = render(true, 0, Level::ERROR, "jade", "x", &[]);
        assert!(info.contains("\x1b[32m") && error.contains("\x1b[1;31m"), "green for info, bold red for errors");
    }

    #[test]
    fn colour_is_on_unless_it_is_turned_off() {
        assert!(wants_colour(None, None));
        assert!(wants_colour(Some("always"), Some("1")));
        assert!(!wants_colour(Some("never"), None));
        assert!(!wants_colour(None, Some("1")), "NO_COLOR is respected");
        assert!(wants_colour(None, Some("")), "an empty NO_COLOR is not set");
    }

    #[test]
    fn lengths_and_sizes_read_as_people_write_them() {
        assert_eq!(clock(0), "0:00");
        assert_eq!(clock(213_573), "3:33");
        assert_eq!(clock(3_723_000), "1:02:03");
        assert_eq!(megabytes(25_270_000), "24.1MB");
        assert_eq!(percent(0.0184), "1.8%");
        assert_eq!(uptime(59), "59s");
        assert_eq!(uptime(7_380), "2h03m");
        assert_eq!(uptime(180_000), "2d02h");
    }
}
