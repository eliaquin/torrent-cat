use super::cues::Cue;
use std::ops::Range;

pub const PER_MS: usize = 32;
pub const OVERLAP: usize = 480;

#[derive(Debug)]
pub struct Clip {
    pub audio: Range<usize>,
    pub speech: Vec<Range<usize>>,
}

pub fn detect(pcm: &[u8], owned: Range<usize>, timed: bool) -> Vec<Clip> {
    let samples: Vec<i16> = pcm
        .chunks_exact(2)
        .map(|s| i16::from_le_bytes([s[0], s[1]]))
        .collect();
    let options = earshot::SegmenterOptions::default()
        .with_attack_threshold(0.5)
        .with_decay_threshold(0.35);
    let mut spans: Vec<Range<usize>> = Vec::new();
    for segment in earshot::segments(samples.as_slice(), &options) {
        let start = (segment.start_frame() * 16).max(owned.start);
        let end = (segment.end_frame() * 16)
            .min(owned.end)
            .min(pcm.len() / PER_MS);
        if start >= end {
            continue;
        }
        if let Some(last) = spans.last_mut()
            && start <= last.end + 300
        {
            last.end = end;
        } else {
            spans.push(start..end);
        }
    }
    if !timed {
        spans = phrase_boundaries(spans, &samples);
    }
    pack(spans, pcm.len() / PER_MS, timed)
}

// A single turn can run for minutes without crossing the VAD silence threshold.
// Anchor internal breaks near a local minimum of energy, not a fixed timer.
fn phrase_boundaries(spans: Vec<Range<usize>>, samples: &[i16]) -> Vec<Range<usize>> {
    let mut result = Vec::new();
    for span in spans {
        let mut start = span.start;
        while span.end - start > 6500 {
            let cut = (start + 3500..=start + 5500)
                .step_by(20)
                .min_by_key(|&ms| {
                    let energy = samples[(ms - 50) * 16..(ms + 50) * 16]
                        .iter()
                        .map(|&v| i64::from(v).pow(2))
                        .sum::<i64>();
                    (energy, ms.abs_diff(start + 4500))
                })
                .unwrap();
            result.push(start..cut);
            start = cut;
        }
        result.push(start..span.end);
    }
    result
}

// Prefer pauses. If a monologue forces a cut, send the start of the next
// clip with acoustic context from the previous clip, including across seeks.
fn pack(spans: Vec<Range<usize>>, duration: usize, timed: bool) -> Vec<Clip> {
    let max = if timed { 300_000 } else { 36_000 };
    let mut clips: Vec<Clip> = Vec::new();
    for span in spans {
        let mut at = span.start;
        while at < span.end {
            let end = span.end.min(at + max);
            if let Some(last) = clips.last_mut()
                && end - last.speech[0].start <= max
                && at - last.speech.last().unwrap().end <= 5000
            {
                last.speech.push(at..end);
                last.audio.end = (end + 100).min(duration);
            } else {
                clips.push(Clip {
                    audio: at.saturating_sub(OVERLAP)..(end + 100).min(duration),
                    speech: std::iter::once(at..end).collect(),
                });
            }
            at = end;
        }
    }
    clips
}

// Align text boundaries with actual speech intervals. Silence never contributes
// to reading time. For continuous speech prefer nearby punctuation/word breaks.
pub fn align(spans: &[Range<usize>], text: &str) -> Vec<Cue> {
    let mut out = vec![];
    let mut rest = text.trim();
    let mut total: usize = spans.iter().map(|s| s.len()).sum();
    for (i, span) in spans.iter().enumerate() {
        if rest.is_empty() {
            break;
        }
        let length = span.len();
        let (phrase, next) = if i + 1 == spans.len() {
            (rest, "")
        } else {
            split(rest, length, total)
        };
        let pieces = (phrase
            .chars()
            .count()
            .div_ceil(76)
            .max(length.div_ceil(6000)))
        .max(1);
        let mut part = phrase.trim();
        let mut start = span.start;
        for left in (1..=pieces).rev() {
            if part.is_empty() || start >= span.end {
                break;
            }
            let (line, tail) = if left == 1 {
                (part, "")
            } else {
                split(part, 1, left)
            };
            let end = if tail.is_empty() {
                span.end
            } else {
                start + (span.end - start).div_ceil(left)
            };
            out.push(Cue {
                start,
                end,
                text: line.trim().to_string(),
            });
            part = tail.trim();
            start = end;
        }
        total -= length;
        rest = next.trim();
    }
    out
}

fn split(text: &str, n: usize, d: usize) -> (&str, &str) {
    let chars = text.chars().count();
    if chars < 2 {
        return (text, "");
    }
    let goal = ((chars * n + d / 2) / d).clamp(1, chars - 1);
    let mut best = (usize::MAX, 0);
    for (i, (byte, c)) in text.char_indices().enumerate() {
        if i == 0 || text[..byte].trim().is_empty() {
            continue;
        }
        let punct = text[..byte].ends_with(['。', '！', '？', '!', '?', '.', ',', '、', '，', '…']);
        let penalty = if punct {
            0
        } else if c.is_whitespace() {
            3
        } else if matches!(c, 'ぁ'..='ヿ' | '一'..='鿿' | 'ก'..='๛') {
            6
        } else {
            continue;
        };
        let score = i.abs_diff(goal) + penalty;
        if score < best.0 {
            best = (score, byte);
        }
    }
    if best.1 == 0 {
        return (text, "");
    }
    text.split_at(best.1)
}

pub fn trim_overlap<'a>(previous: &str, text: &'a str) -> &'a str {
    let mut end = 0;
    for (i, c) in text.char_indices().take(36) {
        let length = i + c.len_utf8();
        if i < 1 || !previous.ends_with(&text[..length]) {
            continue;
        }
        if !c.is_ascii_alphanumeric()
            || (i >= 3
                && text[length..].starts_with(char::is_whitespace)
                && previous[..previous.len() - length]
                    .chars()
                    .next_back()
                    .is_none_or(|x| !x.is_alphanumeric()))
        {
            end = length;
        }
    }
    text[end..].trim_start()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn silence_and_monologues() {
        assert!(detect(&vec![0; PER_MS * 2000], 0..2000, false).is_empty());
        let clips = pack(vec![0..1000, 9000..10000, 20000..100000], 100000, false);
        assert_eq!(clips.len(), 5);
        assert_eq!(clips[3].audio.start, 56000 - OVERLAP);
        assert_eq!(clips[4].audio.end, 100000);
        assert_eq!(trim_overlap("We are here", "here today"), "today");
        assert_eq!(trim_overlap("We are here", "hereafter"), "hereafter");
    }
    #[test]
    fn quiet_word_boundary_in_continuous_speech() {
        let mut samples = vec![300i16; 16 * 9000];
        samples[16 * 4950..16 * 5050].fill(0);
        let spans = phrase_boundaries(std::iter::once(0..9000).collect(), &samples);
        assert_eq!(spans, vec![0..5000, 5000..9000]);
    }
    #[test]
    fn speech_gap_anchors_second_sentence() {
        let cues = align(&[0..1000, 9000..10000], "Hola. Hola.");
        assert_eq!((cues[0].start, cues[0].end), (0, 1000));
        assert_eq!((cues[1].start, cues[1].end), (9000, 10000));
        let cues = align(&[900..2600, 3000..4000], "はい。いいえ。");
        assert_eq!(cues[1].text, "いいえ。");
        assert_eq!(split("Corazón", 1, 2), ("Corazón", ""));
    }
}
