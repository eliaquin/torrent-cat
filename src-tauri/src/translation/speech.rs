use super::{
    api::OpenAi,
    checkpoint::Checkpoint,
    cues::Cue,
    extract,
    voice::{self, Clip, PER_MS},
};
use crate::{core::Core, jobs};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::Path;

#[derive(Default, Serialize, Deserialize)]
pub(super) struct Transcript {
    window: usize,
    next: usize,
    complete: bool,
    cues: Vec<Cue>,
}

pub(super) async fn checkpoint(
    dir: &Path,
    path: &Path,
    stream: usize,
    model: &str,
) -> Result<Checkpoint> {
    let video = jobs::cache_key(path, "speech").await?;
    Checkpoint::new(dir, "speech", (video, stream, model))
}

pub(super) async fn status(
    dir: &Path,
    path: &Path,
    stream: usize,
    model: &str,
) -> Result<&'static str> {
    let saved: Transcript = checkpoint(dir, path, stream, model).await?.load().await?;
    Ok(if saved.complete {
        "saved"
    } else if saved.next > 0 || saved.window > 0 {
        "partial"
    } else {
        "new"
    })
}

fn track_language(tag: &str) -> Option<&str> {
    match tag {
        "eng" => Some("en"),
        "jpn" => Some("ja"),
        "spa" => Some("es"),
        "kor" => Some("ko"),
        "chi" | "zho" => Some("zh"),
        "ger" | "deu" => Some("de"),
        "fra" | "fre" => Some("fr"),
        "por" => Some("pt"),
        "ita" => Some("it"),
        "rus" => Some("ru"),
        "hin" => Some("hi"),
        "ara" => Some("ar"),
        code if code.len() == 2 && code.bytes().all(|b| b.is_ascii_lowercase()) => Some(code),
        _ => None,
    }
}

fn keywords(cues: &[Cue]) -> Vec<String> {
    let mut words: Vec<String> = vec![];
    let mut seen = std::collections::HashSet::new();
    for token in cues
        .iter()
        .rev()
        .take(100)
        .flat_map(|cue| cue.text.split_whitespace())
    {
        if words.len() >= 20 {
            break;
        }
        let word = token.trim_matches(|c: char| !c.is_alphanumeric());
        if (3..=48).contains(&word.len())
            && word.starts_with(char::is_uppercase)
            && word.chars().all(char::is_alphabetic)
            && !seen.insert(word)
            && !words.iter().any(|s| s == word)
        {
            words.push(word.to_owned());
        }
    }
    words
}

pub(super) struct Audio<'a> {
    pub path: &'a Path,
    pub stream: usize,
    pub model: &'a str,
    pub duration: f64,
    pub tag: &'a str,
}

impl Audio<'_> {
    pub async fn run(&self, core: &Core, client: &OpenAi, cache: &Checkpoint) -> Result<Vec<Cue>> {
        const WINDOW: usize = 30 * 60;
        let mut saved: Transcript = cache.load().await?;
        if saved.complete {
            client.status("Using the saved transcript")?;
            return Ok(saved.cues);
        }
        let seconds = self.duration.ceil() as usize;
        let timed = matches!(self.model, "whisper-1" | "gpt-4o-transcribe-diarize");
        while saved.window < seconds {
            let start = saved.window;
            let stop = (start + WINDOW).min(seconds);
            let seek = start.saturating_sub(1);
            let length = stop - seek;
            client.status(format!(
                "Detecting speech · {}–{} min",
                start / 60,
                stop.div_ceil(60)
            ))?;
            let (pcm, clips) = {
                let _permit = core.jobs.acquire().await?;
                let bytes = extract(self.path, self.stream, Some((seek, length)))
                    .await
                    .context("Could not extract this audio track")?;
                tokio::task::spawn_blocking(move || {
                    let clips = voice::detect(&bytes, (start - seek) * 1000..length * 1000, timed);
                    (bytes, clips)
                })
                .await?
            };
            ensure!(
                saved.next <= clips.len(),
                "Audio changed since the previous attempt"
            );
            for (index, clip) in clips.iter().enumerate().skip(saved.next) {
                let at = seek + clip.audio.start / 1000;
                client.status(format!(
                    "Transcribing audio · {}:{:02} of {} min",
                    at / 60,
                    at % 60,
                    seconds.div_ceil(60)
                ))?;
                let context = saved
                    .cues
                    .iter()
                    .rev()
                    .take(8)
                    .rev()
                    .map(|c| c.text.as_str())
                    .collect::<Vec<_>>()
                    .join(" ");
                let context =
                    &context[context.char_indices().rev().nth(599).map_or(0, |(i, _)| i)..];
                let words = keywords(&saved.cues);
                let response = client
                    .recognize(
                        self.model,
                        &pcm[clip.audio.start * PER_MS..clip.audio.end * PER_MS],
                        context,
                        &words,
                        track_language(self.tag),
                    )
                    .await?;
                append(&mut saved.cues, clip, seek * 1000, &response, timed)?;
                saved.next = index + 1;
                cache.save(&saved).await?;
            }
            saved.window = stop;
            saved.next = 0;
            if stop < seconds {
                cache.save(&saved).await?;
            }
        }
        ensure!(!saved.cues.is_empty(), "No dialogue detected on this track");
        saved.complete = true;
        cache.save(&saved).await?;
        Ok(saved.cues)
    }
}

fn append(cues: &mut Vec<Cue>, clip: &Clip, base: usize, value: &Value, timed: bool) -> Result<()> {
    let boundary = base + clip.speech[0].start;
    let from = base + clip.audio.start;
    let mut additions = Vec::new();
    if timed {
        for segment in value["segments"]
            .as_array()
            .context("Missing timed transcript")?
        {
            let point = |key: &str| -> Result<usize> {
                let seconds = segment[key]
                    .as_f64()
                    .context("Invalid transcription timestamp")?;
                ensure!(
                    seconds.is_finite() && seconds >= 0.,
                    "Unexpected transcription time"
                );
                Ok(from + ((seconds * 1000.).round() as usize).min(clip.audio.len()))
            };
            let (start, end) = (point("start")?.max(boundary), point("end")?);
            let text = segment["text"]
                .as_str()
                .context("Missing transcript")?
                .trim();
            if !text.is_empty() && start < end {
                additions.push(Cue {
                    start,
                    end,
                    text: text.to_owned(),
                });
            }
        }
    } else {
        let mut text = value["text"].as_str().context("Missing transcript")?.trim();
        if let Some(last) = cues.last()
            && last.end > from
        {
            text = voice::trim_overlap(&last.text, text);
        }
        additions = voice::align(&clip.speech, text);
        for cue in &mut additions {
            cue.start += base;
            cue.end += base;
        }
    }
    for cue in additions {
        if let Some(last) = cues.last_mut()
            && cue.start < last.end
        {
            if last.text == cue.text {
                last.end = last.end.max(cue.end);
                continue;
            }
            if cue.start <= last.start || cue.end <= last.end {
                // Keep simultaneous speakers even if one turn fits inside the other.
                last.text.push('\n');
                last.text.push_str(&cue.text);
                last.end = last.end.max(cue.end);
                continue;
            }
            last.end = cue.start;
        }
        if cue.start < cue.end {
            cues.push(cue);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn timestamps_and_repeated_terms_survive_seeks() {
        let mut cues = vec![];
        let clip = Clip {
            audio: 520..2000,
            speech: std::iter::once(1000..1900).collect(),
        };
        append(
            &mut cues,
            &clip,
            1799000,
            &json!({"segments":[{"start":0.5,"end":1.2,"text":"Arthur met Arthur."}]}),
            true,
        )
        .unwrap();
        assert_eq!((cues[0].start, cues[0].end), (1800020, 1800720));
        assert_eq!(keywords(&cues), ["Arthur"]);
        assert_eq!(track_language("jpn"), Some("ja"));
    }
}
