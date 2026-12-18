use anyhow::{Context, Result, ensure};

#[derive(Debug)]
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

fn stamp(t: usize) -> String {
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
            !clean.is_empty() && !clean.contains(['\r', '\0']) && clean.len() <= 8192,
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

// 16 kHz mono PCM. Cut at the quietest 200 ms in the window, retaining the
// absolute offset even across long silences. No audio is written to disk.
pub const PER_MS: usize = 32;
pub fn clips(pcm: &[u8], timed: bool) -> Vec<(usize, usize)> {
    const FRAME: usize = 20 * PER_MS;
    let energy: Vec<u64> = pcm
        .chunks(FRAME)
        .map(|frame| {
            frame
                .as_chunks::<2>()
                .0
                .iter()
                .map(|s| {
                    let x = i64::from(i16::from_le_bytes(*s));
                    (x * x) as u64
                })
                .sum::<u64>()
                / 320
        })
        .collect();
    let mut clips = vec![];
    let mut at = 0;
    let max = if timed { 600 * 50 } else { 12 * 50 };
    while at < energy.len() {
        let end = if energy.len() - at <= max {
            energy.len()
        } else {
            let offset = at + max - if timed { 10 * 50 } else { 5 * 50 };
            let best = energy[offset..at + max]
                .windows(10)
                .enumerate()
                .rev()
                .min_by_key(|(_, w)| w.iter().sum::<u64>())
                .unwrap()
                .0;
            offset + best + 5
        };
        let frames = &energy[at..end];
        let audible = |v: &u64| *v > 32 * 32;
        if let (Some(first), Some(last)) = (
            frames.iter().position(audible),
            frames.iter().rposition(audible),
        ) {
            let start = at + first.saturating_sub(5);
            let finish = end.min(at + last + 6);
            clips.push((start * FRAME, pcm.len().min(finish * FRAME)));
        }
        at = end;
    }
    clips
}

pub fn approximate(start: usize, end: usize, text: &str) -> Vec<Cue> {
    let text = text.trim();
    if text.is_empty() || start >= end {
        return vec![];
    }
    let count = text.chars().count();
    let mut result = vec![];
    let mut used = 0;
    for sentence in text.split_inclusive(['。', '！', '？', '!', '?', '.', '\n']) {
        let from = start + (end - start) * used / count;
        used += sentence.chars().count();
        let to = start + (end - start) * used / count;
        if !sentence.trim().is_empty() && from < to {
            result.push(Cue {
                start: from,
                end: to,
                text: sentence.trim().into(),
            });
        }
    }
    result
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

    #[test]
    fn keep_absolute_offsets_across_silence() {
        let mut pcm = vec![0; PER_MS * 30000];
        pcm[1000 * PER_MS..5000 * PER_MS].fill(9);
        pcm[25000 * PER_MS..28000 * PER_MS].fill(9);
        let pieces = clips(&pcm, false);
        assert_eq!(
            pieces,
            vec![
                (900 * PER_MS, 5100 * PER_MS),
                (24900 * PER_MS, 28100 * PER_MS)
            ]
        );
        let split = approximate(24900, 28100, "はい。いいえ。");
        assert_eq!(split.len(), 2);
        assert_eq!(split[0].end, split[1].start);
        assert_eq!(split[1].end, 28100);
    }
}
