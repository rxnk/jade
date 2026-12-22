//! Lyrics from LRCLIB, in the LavaLyrics plugin's format. Only fetched when a client asks.

use std::{sync::OnceLock, time::Duration};

use serde_json::{Value, json};

use crate::track::TrackInfo;

const API: &str = "https://lrclib.net/api/search";
/// How far off the length may be.
const SLACK_MS: u64 = 15_000;

fn query(info: &TrackInfo) -> String {
    // drop "(Official Video)", "[4K]" and so on
    let (mut title, mut depth) = (String::new(), 0u32);
    for c in info.title.chars() {
        match c {
            '(' | '[' => depth += 1,
            ')' | ']' => depth = depth.saturating_sub(1),
            _ if depth == 0 => title.push(c),
            _ => {}
        }
    }
    let title = title.split_whitespace().collect::<Vec<_>>().join(" ");
    let title = if title.is_empty() { info.title.clone() } else { title };
    // YouTube titles often have the artist in them already
    if info.source_name == "youtube" && title.contains(" - ") {
        return title;
    }
    format!("{} {title}", info.author.trim_end_matches(" - Topic").trim_end_matches("VEVO"))
}

/// Parses `[01:02.34] words`.
fn lines(synced: &str) -> Vec<Value> {
    let timed = synced.lines().filter_map(|line| {
        let (time, words) = line.strip_prefix('[')?.split_once(']')?;
        let (minutes, seconds) = time.split_once(':')?;
        let at = minutes.parse::<u64>().ok()? as f64 * 60.0 + seconds.parse::<f64>().ok()?;
        Some(((at * 1000.0).round() as u64, words.trim()))
    });
    let timed: Vec<(u64, &str)> = timed.collect();
    let next = timed.iter().skip(1).map(|(at, _)| Some(*at)).chain([None]);
    let line = |((at, words), next): (&(u64, &str), Option<u64>)| json!({"timestamp": at, "duration": next.map(|next| next.saturating_sub(*at)), "line": words, "plugin": {}});
    timed.iter().zip(next).map(line).collect()
}

/// Closest in length, synced lyrics first.
fn best(found: &Value, length_ms: u64) -> Option<Value> {
    let has = |item: &Value, key: &str| item[key].as_str().is_some_and(|text| !text.is_empty());
    let off = |item: &Value| match item["duration"].as_f64() {
        Some(seconds) if length_ms > 0 => ((seconds * 1000.0) as u64).abs_diff(length_ms),
        _ => SLACK_MS,
    };
    let fits = |item: &&Value| (has(item, "plainLyrics") || has(item, "syncedLyrics")) && off(item) <= SLACK_MS;
    let item = found.as_array()?.iter().filter(fits).min_by_key(|item| (!has(item, "syncedLyrics"), off(item)))?;
    Some(json!({
        "sourceName": "lrclib",
        "provider": "LRCLIB",
        "text": item["plainLyrics"],
        "lines": lines(item["syncedLyrics"].as_str().unwrap_or_default()),
        "plugin": {},
    }))
}

pub async fn of(info: &TrackInfo) -> Result<Option<Value>, String> {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    let build = || {
        let name = concat!("jade/", env!("CARGO_PKG_VERSION"));
        reqwest::Client::builder().user_agent(name).timeout(Duration::from_secs(10)).build().unwrap_or_default()
    };
    let url = reqwest::Url::parse_with_params(API, [("q", query(info))]).map_err(|e| e.to_string())?;
    let response = CLIENT.get_or_init(build).get(url).send().await.map_err(|e| e.to_string())?;
    let bytes = response.error_for_status().map_err(|e| e.to_string())?.bytes().await.map_err(|e| e.to_string())?;
    let found: Value = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    Ok(best(&found, if info.is_stream { 0 } else { info.length }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::tests::info;

    #[test]
    fn the_search_is_for_the_song_not_the_video() {
        let of = |source: &str, title: &str, author: &str| {
            query(&TrackInfo { title: title.into(), author: author.into(), ..info(source) })
        };
        assert_eq!(
            of("youtube", "The Weeknd - Blinding Lights (Official Video) [4K]", "x"),
            "The Weeknd - Blinding Lights"
        );
        assert_eq!(of("youtube", "Like A Virgin", "fakemink - Topic"), "fakemink Like A Virgin");
        assert_eq!(of("spotify", "A - B", "C"), "C A - B");
        assert_eq!(of("spotify", "(Intro)", "C"), "C (Intro)");
    }

    #[test]
    fn timed_lines_know_how_long_they_last() {
        let lines = lines("[ar: someone]\n[00:04.93] In pain\n[01:06.08]\nnot a line");
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0], json!({"timestamp": 4930, "duration": 61150, "line": "In pain", "plugin": {}}));
        assert_eq!((&lines[1]["duration"], &lines[1]["line"]), (&Value::Null, &json!("")));
    }

    #[test]
    fn lyrics_with_times_and_the_tracks_length_are_chosen() {
        let item = |seconds: f64, plain: &str, synced: Value| json!({"duration": seconds, "plainLyrics": plain, "syncedLyrics": synced});
        let found = json!([
            item(300.0, "another recording", json!("[00:01.00] x")),
            item(200.0, "no times", Value::Null),
            item(203.0, "times", json!("[00:01.00] x")),
        ]);
        let chosen = best(&found, 200_000).unwrap();
        assert_eq!((&chosen["text"], chosen["lines"].as_array().unwrap().len()), (&json!("times"), 1));
        assert_eq!(best(&found, 60_000), None);
        assert_eq!(best(&json!([]), 200_000), None);
    }
}
