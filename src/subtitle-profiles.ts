export const subtitleProfiles = {
  economy: { name: "Economy", note: "Compact glossary and short context. No extra translation review.", batch: 96, context: 4, guide: 400, review: 0 },
  balanced: { name: "Balanced", note: "Film-wide glossary and scene context. Reviews flagged lines.", batch: 72, context: 16, guide: 1200, review: 0.2 },
  quality: { name: "High quality", note: "Extended scene context and a second pass over every line.", batch: 48, context: 32, guide: 1200, review: 1 },
} as const;
export type SubtitleProfile = keyof typeof subtitleProfiles;
export type TranscriptStatus = {
  transcript: "new" | "partial" | "saved";
  analyzed: boolean;
  alternate: SubtitleProfile | null;
};

// Standard short-context rates. See README for the assumptions behind this estimate.
const textRates: Record<string, [number, number]> = {
  "gpt-6.3-astra": [8, 40], "gpt-6.2-sol": [2, 10], "gpt-6.1-terra": [1, 5], "gpt-6-luna": [0.1, 0.5],
};

export function estimateSubtitles(seconds: number, profile: SubtitleProfile, translation: string, audio?: string) {
  if (!Number.isFinite(seconds) || seconds <= 0 || !Object.hasOwn(textRates, translation)) return null;
  const audioRate = !audio ? 0 : audio === "gpt-transcribe" ? 0.0045 : audio === "whisper-1" ? 0.006 : null;
  if (audioRate == null) return null;
  const [inputRate, outputRate] = textRates[translation];
  const { batch, context, guide, review } = subtitleProfiles[profile];
  const minutes = seconds / 60;
  const lines = Math.ceil(minutes * 14);
  const requests = Math.ceil(lines / batch);
  const analysis = Math.ceil(lines / 1800);
  const input = lines * 14 + analysis * 300 + requests * (guide + 300 + context * 80)
    + lines * 44 + (review ? requests * (guide + 300 + context * 100) + lines * 48 : 0);
  const output = analysis * guide + lines * 20 * (1 + review);
  return minutes * audioRate + (input * inputRate + output * outputRate) / 1_000_000;
}
