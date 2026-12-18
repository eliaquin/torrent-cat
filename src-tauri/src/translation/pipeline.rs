use super::{
    api::OpenAi,
    checkpoint::Checkpoint,
    cues::{self, Cue},
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeSet, HashMap},
    ops::Range,
};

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
    // Older v1 checkpoints contain only the completed batches above.
    #[serde(default)]
    pending: Option<Pending>,
    #[serde(default)]
    originals: BTreeSet<usize>,
    #[serde(default)]
    unreviewed: BTreeSet<usize>,
}

const MAX_RETRIES: usize = 2;

#[derive(Clone, Serialize, Deserialize)]
struct Pending {
    range: Range<usize>,
    ids: Vec<usize>,
    review: bool,
    retries: usize,
}

#[derive(Default, Serialize, Debug)]
pub(super) struct Report {
    pub warnings: usize,
    pub originals: Vec<String>,
    pub unreviewed: Vec<String>,
}

pub(super) fn checkpoint(
    dir: &std::path::Path,
    cues: &[Cue],
    lang: &str,
    model: &str,
    profile: Profile,
) -> Result<Checkpoint> {
    Checkpoint::new(dir, "translation", (cues, lang, model, profile))
}

pub(super) async fn analyzed(cache: &Checkpoint, total: usize) -> Result<bool> {
    let work: Work = cache.load().await?;
    Ok(total > 0 && work.analyzed == total)
}

fn valid_line(value: &Value) -> Option<String> {
    let raw = value.as_str()?;
    if raw.len() > 8192 || raw.contains('\0') {
        return None;
    }
    let line = wrap(raw);
    (!line.is_empty() && line.len() <= 8192 && !line.contains('\r')).then_some(line)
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
        flags[i] = work.originals.contains(&i)
            || readability(cues, i, line)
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

    async fn batch(&self, work: &Work, pending: &Pending) -> Result<Value> {
        let range = &pending.range;
        let ids = &pending.ids;
        let review = pending.review;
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
                json!([
                    i,
                    cue.text,
                    work.lines.get(i).filter(|s| !s.is_empty()),
                    cue.start,
                    cue.end
                ])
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
        let repair = if pending.retries > 0 {
            "The requested IDs were missing or invalid. Return a nonempty string for each, including interjections, fragments, sounds and single characters. Keep the original if there is no natural translation."
        } else {
            ""
        };
        let instructions = format!(
            "{action} {repair} Scene rows are [id, original, translation or null, start_ms, end_ms]. Use the shared guide and surrounding dialogue for natural, consistent character voices. Preserve the meaning of signs and songs, honorifics and proper names. Keep text already in the target language. Each ID must contain only its own dialogue, without commentary or markup. Never merge or omit lines. Aim for 17 characters per second, at most two lines of 42 characters each."
        );
        let name = if review {
            "subtitle_review"
        } else {
            "subtitles"
        };
        self.client
            .structured(self.model, name, &instructions, input, schema)
            .await
    }

    // A response commits each usable ID immediately. A retry, even after an
    // interruption, only asks for the remaining IDs in this scene.
    async fn finish_batch(&self, work: &mut Work, mut pending: Pending) -> Result<()> {
        ensure!(
            pending.range.start < pending.range.end
                && pending.range.end <= self.cues.len()
                && pending.retries <= MAX_RETRIES
                && !pending.ids.is_empty()
                && pending.ids.iter().all(|id| pending.range.contains(id))
                && if pending.review {
                    pending.range.start == work.reviewed && work.lines.len() == self.cues.len()
                } else if pending.retries == 0 {
                    pending.range.start == work.lines.len()
                } else {
                    pending.range.end == work.lines.len()
                },
            "Invalid saved subtitle batch"
        );
        loop {
            if pending.retries > 0 {
                self.client.status(format!(
                    "Retrying {} lines · {} of {MAX_RETRIES}",
                    pending.ids.len(),
                    pending.retries
                ))?;
            }
            let response = self.batch(work, &pending).await?;
            if !pending.review {
                work.lines.resize(pending.range.end, String::new());
            }
            pending.ids.retain(|&id| {
                let Some(line) = valid_line(&response[id.to_string()]) else {
                    return true;
                };
                let unchanged = line == wrap(&self.cues[id].text);
                if unchanged
                    && pending.review
                    && pending.retries > 0
                    && !work.originals.contains(&id)
                    && line != work.lines[id]
                {
                    // A repair may echo the source as its fallback. Keep the first pass.
                    return true;
                }
                if !unchanged {
                    work.originals.remove(&id);
                } else if !pending.review && pending.retries > 0 {
                    work.originals.insert(id);
                }
                work.lines[id] = line;
                false
            });
            if pending.ids.is_empty() || pending.retries == MAX_RETRIES {
                for id in pending.ids {
                    if !pending.review {
                        work.lines[id] = cues::original(&self.cues[id]);
                        work.originals.insert(id);
                    } else if !work.originals.contains(&id) {
                        // A failed review must never destroy a good first pass.
                        work.unreviewed.insert(id);
                    }
                }
                if pending.review {
                    work.reviewed = pending.range.end;
                }
                work.pending = None;
                return self.cache.save(work).await;
            }
            pending.retries += 1;
            work.pending = Some(pending.clone());
            self.cache.save(work).await?;
        }
    }

    pub async fn run(&self, require_guide: bool) -> Result<(String, Report)> {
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
        ensure!(
            !require_guide || work.analyzed == cues.len(),
            "Saved film guide changed. Check the language, model and profile before retrying."
        );
        if work.analyzed > 0 {
            self.client.status(format!(
                "Resuming · {} lines saved",
                work.lines.iter().filter(|line| !line.is_empty()).count()
            ))?;
        }
        self.analyze(&mut work).await?;
        if let Some(pending) = work.pending.take() {
            self.finish_batch(&mut work, pending).await?;
        }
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
            self.finish_batch(
                &mut work,
                Pending {
                    range,
                    ids,
                    review: false,
                    retries: 0,
                },
            )
            .await?;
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
                    self.finish_batch(
                        &mut work,
                        Pending {
                            range,
                            ids,
                            review: true,
                            retries: 0,
                        },
                    )
                    .await?;
                } else {
                    work.reviewed = range.end;
                    self.cache.save(&work).await?;
                }
            }
        }
        let warnings = work
            .lines
            .iter()
            .enumerate()
            .filter(|(i, line)| readability(cues, *i, line))
            .count();
        let mut text = cues::render(cues, &work.lines)?;
        let mut report = Report {
            warnings,
            ..Default::default()
        };
        for (ids, kind, list) in [
            (&work.originals, "original text", &mut report.originals),
            (
                &work.unreviewed,
                "first translation",
                &mut report.unreviewed,
            ),
        ] {
            for &id in ids {
                let cue = cues.get(id).context("Invalid saved review marker")?;
                let label = format!("#{} · {}", id + 1, cues::stamp(cue.start));
                text.push_str(&format!("NOTE TorrentCat review {label} · {kind}\n\n"));
                list.push(label);
            }
        }
        Ok((text, report))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn legacy_guide_and_completed_lines_remain_readable() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let cache = Checkpoint::new(tmp.path(), "translation", "old")?;
        cache
            .save(&json!({
                "analyzed":2, "reviewed":0, "lines":["Hola"],
                "memory":{"story":"A film","characters":"Arthur","style":"Natural",
                    "glossary":[{"source":"Tower","target":"Torre"}]}
            }))
            .await?;
        assert!(analyzed(&cache, 2).await?);
        let work: Work = cache.load().await?;
        assert_eq!(work.memory.glossary[0].target, "Torre");
        assert_eq!(work.lines, ["Hola"]);
        assert!(work.pending.is_none() && work.originals.is_empty() && work.unreviewed.is_empty());
        Ok(())
    }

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
