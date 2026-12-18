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
    // dir already identifies the torrent hash and file index. Reopening a
    // torrent can change its path or mtime without changing the audio.
    let stable = Checkpoint::new(dir, "transcript", (stream, model))?;
    let video = jobs::cache_key(path, "speech").await?;
    let old = Checkpoint::new(dir, "speech", (video, stream, model))?;
    stable.import(&old).await?;
    Ok(stable)
}

impl Transcript {
    pub(super) fn completed_cues(&self) -> Option<&[Cue]> {
        self.complete.then_some(&self.cues)
    }

    pub(super) fn status(&self) -> &'static str {
        if self.complete {
            "saved"
        } else if self.next > 0 || self.window > 0 {
            "partial"
        } else {
            "new"
        }
    }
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
    pub async fn run(
        &self,
        core: &Core,
        client: &OpenAi,
        cache: &Checkpoint,
        expected: Option<&str>,
    ) -> Result<Vec<Cue>> {
        const WINDOW: usize = 30 * 60;
        let mut saved: Transcript = cache.load().await?;
        if let Some("saved" | "partial") = expected {
            ensure!(
                saved.complete || Some(saved.status()) == expected,
                "Saved speech progress changed. Check the audio track and model before retrying."
            );
        }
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

    #[tokio::test]
    async fn legacy_progress_survives_reopen_and_atomic_saves() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path();
        let path = dir.join("movie");
        std::fs::write(&path, b"video")?;
        let model = "gpt-transcribe";
        let video = jobs::cache_key(&path, "speech").await?;
        let legacy = Checkpoint::new(dir, "speech", (video, 1, model))?;
        legacy
            .save(&json!({
                "window":1800, "next":7, "complete":false,
                "cues":[{"start":100,"end":900,"text":"Hello"}]
            }))
            .await?;
        let cache = checkpoint(dir, &path, 1, model).await?;
        assert_eq!(cache.load::<Transcript>().await?.status(), "partial");
        let moved = dir.join("reopened");
        std::fs::rename(path, &moved)?;
        let reopened = checkpoint(dir, &moved, 1, model).await?;
        let mut saved: Transcript = reopened.load().await?;
        assert_eq!((saved.window, saved.next), (1800, 7));
        assert_eq!(saved.cues[0].text, "Hello");
        saved.complete = true;
        reopened.save(&saved).await?;
        assert_eq!(legacy.load::<Transcript>().await?.status(), "partial");
        assert_eq!(cache.load::<Transcript>().await?.status(), "saved");
        for (stream, speech_model) in [(2, model), (1, "whisper-1")] {
            let other = checkpoint(dir, &moved, stream, speech_model).await?;
            assert_eq!(other.load::<Transcript>().await?.status(), "new");
        }
        Ok(())
    }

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
