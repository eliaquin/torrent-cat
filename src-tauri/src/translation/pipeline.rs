use super::{
    api::OpenAi,
    checkpoint::Checkpoint,
    cues::{self, Cue},
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{collections::HashMap, ops::Range};

#[derive(Default, Copy, Clone, Serialize, Deserialize, PartialEq, Eq, Debug)]
#[serde(rename_all = "lowercase")]
pub enum Profile {
    Economy,
    #[default]
    Balanced,
    Quality,
}
impl Profile {
    pub fn label(self) -> &'static str {
        match self {
            Self::Economy => "Economy",
            Self::Balanced => "Balanced",
            Self::Quality => "High quality",
        }
    }
    fn settings(self) -> (usize, usize) {
        // Maximum lines in one batch and nearby lines on each side.
        match self {
            Self::Economy => (96, 4),
            Self::Balanced => (72, 16),
            Self::Quality => (48, 32),
        }
    }
}

#[derive(Default, Serialize, Deserialize)]
struct Term {
    source: String,
    target: String,
}
#[derive(Default, Serialize, Deserialize)]
struct Memory {
    story: String,
    characters: String,
    style: String,
    glossary: Vec<Term>,
}
#[derive(Default, Serialize, Deserialize)]
struct Work {
    analyzed: usize,
    memory: Memory,
    lines: Vec<String>,
    reviewed: usize,
}

fn section_end(cues: &[Cue], start: usize, max: usize, bytes: usize) -> usize {
    let mut used = 0;
    let mut end = start;
    while end < cues.len() && end - start < max {
        used += cues[end].text.len();
        if end > start && used > bytes {
            break;
        }
        end += 1;
    }
    end
}

// Dialogue gaps are scene-change candidates. Avoid splitting conversations
// at a fixed line count, without creating a separate request for every pause.
fn scene(cues: &[Cue], start: usize, max: usize) -> Range<usize> {
    let end = section_end(cues, start, max, 32_000);
    if end == cues.len() {
        return start..end;
    }
    let cut = (start + (end - start).div_ceil(2)..=end)
        .map(|i| (cues[i].start.saturating_sub(cues[i - 1].end), i))
        .filter(|(gap, _)| *gap >= 1800)
        .max()
        .map_or(end, |(_, i)| i);
    start..cut
}

fn wrap(line: &str) -> String {
    let lines: Vec<_> = line
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if lines.len() == 2 && lines.iter().all(|s| s.chars().count() <= 42) {
        return lines.join("\n");
    }
    let text = line.split_whitespace().collect::<Vec<_>>().join(" ");
    let len = text.chars().count();
    if len <= 42 {
        return text;
    }
    let mut best = None;
    for (i, (byte, c)) in text.char_indices().enumerate() {
        if c == ' ' || (i > 0 && !c.is_ascii() && !c.is_alphabetic() && !c.is_numeric()) {
            let score = i.abs_diff(len / 2);
            if best.is_none_or(|(s, _)| score < s) {
                best = Some((score, byte));
            }
        }
    }
    if let Some((_, byte)) = best {
        format!("{}\n{}", text[..byte].trim(), text[byte..].trim())
    } else if !text.is_ascii() && !text.contains(' ') {
        let byte = text.char_indices().nth(len / 2).unwrap().0;
        format!("{}\n{}", &text[..byte], &text[byte..])
    } else {
        text
    }
}

fn readability(cues: &[Cue], i: usize, line: &str) -> bool {
    let c = &cues[i];
    let ms = c.end - c.start;
    !(700..=7500).contains(&ms)
        || (i > 0 && cues[i - 1].end > c.start)
        || line.lines().any(|l| l.chars().count() > 42)
        || line.lines().count() > 2
        || (line.chars().count() as u128) * 1000 > 20 * ms as u128
}

fn issues(cues: &[Cue], work: &Work) -> Vec<bool> {
    let mut known = HashMap::new();
    let mut flags = vec![false; cues.len()];
    for (i, (cue, line)) in cues.iter().zip(&work.lines).enumerate() {
        let source = cue.text.trim();
        flags[i] = readability(cues, i, line)
            || (source.len() > 16 && source == line.trim())
            || work.memory.glossary.iter().any(|t| {
                source.contains(&t.source)
                    && !line.to_lowercase().contains(&t.target.to_lowercase())
            });
        if let Some(&j) = known.get(source) {
            if work.lines[j] != *line {
                flags[i] = true;
                flags[j] = true;
            }
        } else {
            known.insert(source, i);
        }
    }
    flags
}

pub struct Translator<'a> {
    pub model: &'a str,
    pub language: &'a str,
    pub profile: Profile,
    pub client: &'a OpenAi,
    pub cues: &'a [Cue],
    pub cache: &'a Checkpoint,
}

impl Translator<'_> {
    async fn analyze(&self, work: &mut Work) -> Result<()> {
        let cues = self.cues;
        while work.analyzed < cues.len() {
            let end = section_end(cues, work.analyzed, 2000, 100_000);
            self.client.status(format!(
                "Building the film glossary · {} of {} lines",
                end,
                cues.len()
            ))?;
            let lines: Vec<_> = cues[work.analyzed..end]
                .iter()
                .map(|c| c.text.as_str())
                .collect();
            let depth = if self.profile == Profile::Economy {
                "Compact guide, up to 8 key terms and 3 lead characters."
            } else {
                "Include recurring names, consistent translations, pronouns, relationships, register, forms of address and callbacks. Keep the guide under 1200 words and 60 terms."
            };
            let instructions = format!(
                "Create a film-wide translation guide for the target language. Merge this section into the previous guide, retaining earlier decisions. Distinguish speakers only when supported by the dialogue. Never invent missing facts. {depth}"
            );
            let schema = json!({"type":"object","additionalProperties":false,
                "required":["story","characters","style","glossary"],
                "properties":{"story":{"type":"string"},"characters":{"type":"string"},"style":{"type":"string"},
                "glossary":{"type":"array","items":{"type":"object","properties":{"source":{"type":"string"},"target":{"type":"string"}},"required":["source","target"],"additionalProperties":false}}}});
            let guide=self.client.structured(self.model,"film_guide",&instructions,
                json!({"target_language":self.language,"previous_guide":work.memory,"dialogue":lines}),schema).await?;
            ensure!(guide.to_string().len() <= 32_000, "Film guide is too large");
            work.memory = serde_json::from_value(guide).context("Invalid film guide")?;
            work.analyzed = end;
            self.cache.save(work).await?;
        }
        Ok(())
    }

    async fn batch(
        &self,
        work: &Work,
        range: Range<usize>,
        ids: &[usize],
        review: bool,
    ) -> Result<Vec<String>> {
        let (_, near) = self.profile.settings();
        let mut start = range.start.saturating_sub(near);
        let mut end = (range.end + near).min(self.cues.len());
        // Bound the additional context even for unusually large external subtitles.
        while start < range.start
            && self.cues[start..range.start]
                .iter()
                .map(|c| c.text.len())
                .sum::<usize>()
                > 16_000
        {
            start += 1;
        }
        while end > range.end
            && self.cues[range.end..end]
                .iter()
                .map(|c| c.text.len())
                .sum::<usize>()
                > 16_000
        {
            end -= 1;
        }
        let context: Vec<_> = (start..end)
            .map(|i| {
                let cue = &self.cues[i];
                json!([i, cue.text, work.lines.get(i), cue.start, cue.end])
            })
            .collect();
        let keys: Vec<_> = ids.iter().map(usize::to_string).collect();
        let fields: serde_json::Map<_, _> = keys
            .iter()
            .map(|id| (id.clone(), json!({"type":"string"})))
            .collect();
        let schema = json!({"type":"object","additionalProperties":false,"required":keys,"properties":fields});
        let input = json!({"target_language":self.language,"guide":work.memory,"scene":context,"translate_ids":keys});
        let action = if review {
            "Review existing translations. Correct names, meaning, register, grammar, omissions and reading speed. Return good lines unchanged."
        } else {
            "Translate each requested ID."
        };
        let instructions = format!(
            "{action} Scene rows are [id, original, translation or null, start_ms, end_ms]. Use the shared guide and surrounding dialogue for natural, consistent character voices. Preserve the meaning of signs and songs, honorifics and proper names. Keep text already in the target language. Each ID must contain only its own dialogue, without commentary or markup. Never merge or omit lines. Aim for 17 characters per second, at most two lines of 42 characters each."
        );
        let name = if review {
            "subtitle_review"
        } else {
            "subtitles"
        };
        let response = self
            .client
            .structured(self.model, name, &instructions, input, schema)
            .await?;
        keys.iter()
            .map(|key| {
                let line = response[key].as_str().context("Incomplete translation")?;
                ensure!(
                    !line.trim().is_empty() && line.len() <= 8192 && !line.contains('\0'),
                    "Invalid translated subtitle"
                );
                Ok(wrap(line))
            })
            .collect()
    }

    pub async fn run(&self) -> Result<(String, usize)> {
        let cues = self.cues;
        ensure!(
            !cues.is_empty()
                && cues
                    .iter()
                    .all(|c| c.start < c.end && c.text.len() <= 120_000),
            "Invalid or oversized subtitle"
        );
        let mut work: Work = self.cache.load().await?;
        ensure!(
            work.analyzed <= cues.len()
                && work.lines.len() <= cues.len()
                && work.reviewed <= work.lines.len(),
            "Invalid translation progress"
        );
        if work.analyzed > 0 {
            self.client
                .status(format!("Resuming · {} lines saved", work.lines.len()))?;
        }
        self.analyze(&mut work).await?;
        let (size, _) = self.profile.settings();
        while work.lines.len() < cues.len() {
            let range = scene(cues, work.lines.len(), size);
            self.client.status(format!(
                "Translating · {}–{} of {}",
                range.start + 1,
                range.end,
                cues.len()
            ))?;
            let ids: Vec<_> = range.clone().collect();
            let lines = self.batch(&work, range, &ids, false).await?;
            work.lines.extend(lines);
            self.cache.save(&work).await?;
        }
        if self.profile != Profile::Economy {
            let flags = issues(cues, &work);
            while work.reviewed < cues.len() {
                let range = scene(cues, work.reviewed, size);
                let ids: Vec<_> = range
                    .clone()
                    .filter(|&i| self.profile == Profile::Quality || flags[i])
                    .collect();
                if !ids.is_empty() {
                    self.client.status(format!(
                        "Reviewing · {}–{} of {}",
                        range.start + 1,
                        range.end,
                        cues.len()
                    ))?;
                    let lines = self.batch(&work, range.clone(), &ids, true).await?;
                    for (i, line) in ids.into_iter().zip(lines) {
                        work.lines[i] = line;
                    }
                }
                work.reviewed = range.end;
                self.cache.save(&work).await?;
            }
        }
        let warnings = work
            .lines
            .iter()
            .enumerate()
            .filter(|(i, line)| readability(cues, *i, line))
            .count();
        Ok((cues::render(cues, &work.lines)?, warnings))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scenes_prefer_pauses_and_review_detects_drift() {
        let mut cues: Vec<_> = (0..10)
            .map(|i| Cue {
                start: i * 2000,
                end: i * 2000 + 1800,
                text: format!("Line {i}"),
            })
            .collect();
        for cue in &mut cues[5..] {
            cue.start += 8000;
            cue.end += 8000;
        }
        assert_eq!(scene(&cues, 0, 8), 0..5);
        cues[9].text = cues[0].text.clone();
        cues[6].start = cues[5].end - 10;
        let mut work = Work {
            lines: (0..10).map(|i| format!("Línea {i}")).collect(),
            ..Default::default()
        };
        work.lines[1] = "x".repeat(40);
        work.lines[2] = "word ".repeat(26);
        let flags = issues(&cues, &work);
        assert!(flags[0] && flags[9] && flags[6] && flags[1] && flags[2]);
        assert!(!flags[3]);
        assert_eq!(
            wrap("Never leave without a light to show you the way back home.")
                .lines()
                .count(),
            2
        );
    }
}
