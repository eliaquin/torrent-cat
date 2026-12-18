use anyhow::{Context, Result, ensure};

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Cue {
    pub start: usize,
    pub end: usize,
    pub text: String,
}

fn millis(s: &str) -> Option<usize> {
    let mut parts = s.split(':').rev();
    let (sec, ms) = parts.next()?.split_once(['.', ','])?;
    let min = parts.next()?.parse::<usize>().ok()?;
    let hour = parts.next().unwrap_or("0").parse::<usize>().ok()?;
    let sec = sec.parse::<usize>().ok()?;
    if parts.next().is_some() || min >= 60 || sec >= 60 || ms.len() != 3 {
        return None;
    }
    hour.checked_mul(3_600_000)?
        .checked_add((min * 60 + sec) * 1000 + ms.parse::<usize>().ok()?)
}

pub(super) fn stamp(t: usize) -> String {
    format!(
        "{:02}:{:02}:{:02}.{:03}",
        t / 3600000,
        t / 60000 % 60,
        t / 1000 % 60,
        t % 1000
    )
}

pub fn parse(input: &str) -> Result<Vec<Cue>> {
    let mut result = vec![];
    let normalized = input
        .trim_start_matches('\u{feff}')
        .replace("\r\n", "\n")
        .replace('\r', "\n");
    let mut lines = normalized.lines();
    while let Some(line) = lines.next() {
        if line.trim().is_empty() {
            continue;
        }
        let block = std::iter::once(line)
            .chain(lines.by_ref().take_while(|s| !s.trim().is_empty()))
            .collect::<Vec<_>>();
        if line.starts_with("WEBVTT")
            || line.starts_with("NOTE")
            || matches!(line, "STYLE" | "REGION")
        {
            continue;
        }
        let index = usize::from(!line.contains("-->"));
        let (from, to) = block
            .get(index)
            .and_then(|v| v.split_once("-->"))
            .context("Invalid subtitle timing")?;
        let start = millis(from.trim()).context("Invalid subtitle start")?;
        let end = to
            .split_whitespace()
            .next()
            .and_then(millis)
            .context("Invalid subtitle end")?;
        ensure!(start < end, "Invalid subtitle duration");
        let text = block[index + 1..].join("\n");
        if !text.is_empty() {
            result.push(Cue { start, end, text });
        }
    }
    ensure!(!result.is_empty(), "No subtitle text found");
    Ok(result)
}

// Source captions may exceed the model output cap. Keep the full text,
// while removing invalid WebVTT controls and preventing empty cues.
pub(super) fn original(cue: &Cue) -> String {
    let source = cue.text.replace('\0', "�").replace('\r', "\n");
    if source.trim().is_empty() {
        "…".into()
    } else {
        source
    }
}

pub fn render(cues: &[Cue], translated: &[String]) -> Result<String> {
    ensure!(
        !cues.is_empty() && cues.len() == translated.len(),
        "Incomplete translation"
    );
    let mut result = String::from("WEBVTT\n\n");
    for (cue, text) in cues.iter().zip(translated) {
        let clean = text
            .lines()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .collect::<Vec<_>>()
            .join("\n");
        ensure!(
            !clean.is_empty()
                && !clean.contains(['\r', '\0'])
                && (clean.len() <= 8192 || *text == original(cue)),
            "Invalid subtitle returned by the model"
        );
        let safe = clean
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;");
        result.push_str(&format!(
            "{} --> {}\n{safe}\n\n",
            stamp(cue.start),
            stamp(cue.end)
        ));
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_video_timestamps_are_not_clock_times() {
        assert_eq!(millis("25:01:02.345"), Some(90_062_345));
        assert_eq!(millis(&format!("{}:00:00.000", usize::MAX)), None);
    }

    #[test]
    fn preserve_timing_but_disallow_injected_cues() {
        let cues=parse("WEBVTT\n\nNOTE ignore\nmetadata\n\nID\n00:01.010 --> 00:04.500 align:start\nHello\nworld\n").unwrap();
        assert_eq!(cues[0].text, "Hello\nworld");
        let safe = render(
            &cues,
            &["Hola\n\n00:00:01.000 --> 00:00:12.000\n<script>".into()],
        )
        .unwrap();
        assert!(safe.contains("00:00:01.010 --> 00:00:04.500"));
        assert_eq!(safe.matches("-->").count(), 1);
        assert!(!safe.contains("<script>"));
        assert!(render(&cues, &[]).is_err());
        assert!(parse("WEBVTT\n\n00:04.000 --> 00:01.000\nBad").is_err());
    }
}
