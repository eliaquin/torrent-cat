import { useEffect, useRef, useState } from "react";
import { Channel, invoke } from "@tauri-apps/api/core";
import { open } from "@tauri-apps/plugin-dialog";
import type { Playing, Preferences } from "./types";
import type { TranslationTrack } from "./player-controls";
import { Button, Dialog } from "./ui";
import { estimateSubtitles, subtitleProfiles, type SubtitleProfile, type TranscriptStatus } from "./subtitle-profiles";

function ProfileSelect({ value, onChange, disabled = false, label }: {
  value: SubtitleProfile;
  onChange: (profile: SubtitleProfile) => void;
  disabled?: boolean;
  label: string;
}) {
  return <>
    <label className="profile-select">{label}
      <select className="text-input" disabled={disabled} value={value}
        onChange={(e) => onChange(e.target.value as SubtitleProfile)}>
        {Object.entries(subtitleProfiles).map(([id, info]) => <option key={id} value={id}>{info.name}</option>)}
      </select>
    </label>
    <p>{subtitleProfiles[value].note}</p>
  </>;
}

export function SubtitleSettings({ prefs, update, report }: {
  prefs: Preferences;
  update: (next: Preferences) => Promise<void>;
  report: (error: unknown) => void;
}) {
  const [saved, setSaved] = useState<boolean | null>(null);
  const [busy, setBusy] = useState(false);
  const key = useRef<HTMLInputElement>(null);
  useEffect(() => {
    void invoke<boolean>("openai_key", { remove: false }).then(setSaved).catch(report);
  }, []);
  const store = async (remove: boolean) => {
    const value = key.current?.value.trim();
    if (!remove && !value) return;
    setBusy(true);
    try {
      setSaved(await invoke<boolean>("openai_key", { value: remove ? null : value, remove }));
      if (key.current) key.current.value = "";
    } catch (e) { report(e); }
    finally { setBusy(false); }
  };
  return <>
    <div className="preference">
      <label htmlFor="openai-key">OpenAI API key</label>
      <div className="path-selector-controls">
        <input ref={key} type="password" className="text-input" id="openai-key" autoComplete="off"
          placeholder={saved ? "Enter a replacement key" : "sk-…"} disabled={busy}
          onKeyDown={(e) => { if (e.key === "Enter") void store(false); }} />
        <Button disabled={busy} onClick={() => void store(false)}>{saved ? "Replace key" : "Save key"}</Button>
        {saved && <Button disabled={busy} onClick={() => void store(true)}>Remove</Button>}
      </div>
      <p role="status">{saved ? "Key saved in macOS Keychain." : "Keys are stored in macOS Keychain."} API usage is billed separately.</p>
    </div>
    <div className="preference">
      <ProfileSelect label="Default processing profile" value={prefs.subtitleProfile}
        onChange={(subtitleProfile) => void update({ ...prefs, subtitleProfile })} />
    </div>
    <div className="preference">
      <label htmlFor="subtitleMaxMinutes">Maximum video length (minutes)</label>
      <div className="path-selector-controls">
        <input id="subtitleMaxMinutes" className="text-input" type="number" min={0} step={1}
          max={4294967295} required aria-describedby="subtitle-limit-help"
          key={prefs.subtitleMaxMinutes} defaultValue={prefs.subtitleMaxMinutes}
          onKeyDown={(e) => { if (e.key === "Enter") e.currentTarget.blur(); }}
          onBlur={(e) => {
            const input = e.currentTarget;
            const minutes = input.valueAsNumber;
            const valid = input.validity.valid;
            input.value = String(prefs.subtitleMaxMinutes);
            if (!valid) report("Enter a whole number of minutes or 0 for no limit.");
            else if (minutes !== prefs.subtitleMaxMinutes) void update({ ...prefs, subtitleMaxMinutes: minutes });
          }} />
      </div>
      <p id="subtitle-limit-help">Set to 0 for no limit. Longer videos can take more time and cost more to process.</p>
    </div>
    {([
      ["subtitleLanguage", "Translate into", "Enter a language or regional variant, such as Spanish (Latin America)."],
      ["transcriptionModel", "Transcription model", "Use an Audio Transcriptions model ID. gpt-transcribe uses locally detected speech boundaries. Timing within continuous speech is estimated."],
      ["translationModel", "Translation model", "GPT-6.3 Astra uses its lowest reasoning effort (low). Other models must support Structured Outputs in the Responses API."],
    ] as const).map(([field, label, note]) => (
      <div className="preference" key={field}>
        <label htmlFor={field}>{label}</label>
        <div className="path-selector-controls">
          <input id={field} className="text-input" defaultValue={prefs[field]} spellCheck={false}
            autoComplete="off" maxLength={96} key={prefs[field]}
            onKeyDown={(e) => { if (e.key === "Enter") e.currentTarget.blur(); }}
            onBlur={(e) => {
              const value = e.currentTarget.value.trim();
              e.currentTarget.value = prefs[field];
              if (!value || value.startsWith("sk-")) report("Enter a language or model ID. Use the API key field for credentials.");
              else if (value !== prefs[field]) void update({ ...prefs, [field]: value });
            }} />
        </div>
        <p>{note}</p>
      </div>
    ))}
    <div className="preference">
      <strong>Generate subtitles from the player</strong>
      <p>Open Subtitles → Translate subtitles… on a fully downloaded video. Choose a text track to skip audio transcription. Requires FFmpeg and FFprobe.</p>
    </div>
  </>;
}

type Stream = { index: number; codec_type: string; codec_name: string; tags?: { language?: string; title?: string }; disposition?: { forced?: number } };

export function TranslationDialog({ playing, streams, prefs, seconds, unavailable, saved, close, apply }: {
  playing: Playing;
  streams: Stream[];
  seconds: number;
  prefs: Preferences;
  unavailable: string;
  saved: TranslationTrack[];
  close: () => void;
  apply: (track: TranslationTrack) => Promise<void>;
}) {
  const subtitles = streams.filter((s) => s.codec_type === "subtitle" && !/pgs|dvd_subtitle|dvb_subtitle|xsub/i.test(s.codec_name));
  const audio = streams.filter((s) => s.codec_type === "audio");
  const [chosen, setSource] = useState<string | null>(null);
  const source = chosen ?? String((subtitles.find((s) => !s.disposition?.forced) ?? audio[0] ?? subtitles[0])?.index ?? "file");
  const [path, setPath] = useState("");
  const [profile, setProfile] = useState(prefs.subtitleProfile);
  const [transcript, setTranscript] = useState<TranscriptStatus>("new");
  const [completed, setCompleted] = useState<TranslationTrack | null>(null);
  const [language, setLanguage] = useState(prefs.subtitleLanguage);
  const [status, setStatus] = useState("");
  const [error, setError] = useState("");
  const token = useRef<string | null>(null);
  const mounted = useRef(false);
  const selected = streams.find((s) => String(s.index) === source);
  const fromAudio = selected?.codec_type === "audio";
  const { id, index } = playing;
  useEffect(() => {
    mounted.current = true;
    return () => {
      mounted.current = false;
      if (token.current) void invoke("cancel_translation", { token: token.current }).catch(() => {});
    };
  }, []);
  useEffect(() => {
    let active = true;
    setTranscript("new");
    if (fromAudio && !unavailable) {
      void invoke<TranscriptStatus>("transcript_status", { id, index, stream: selected.index })
        .then((value) => { if (active) setTranscript(value); })
        .catch((e) => { if (active) setError(String(e)); });
    }
    return () => { active = false; };
  }, [id, index, source, unavailable, prefs.transcriptionModel]);
  const needsAudio = fromAudio && transcript !== "saved";
  const estimate = estimateSubtitles(seconds, profile, prefs.translationModel, needsAudio ? prefs.transcriptionModel : undefined);
  const pick = async () => {
    try {
      const file = await open({ filters: [{ name: "Subtitles", extensions: ["srt", "vtt"] }] });
      if (typeof file === "string") setPath(file);
    } catch (e) { setError(String(e)); }
  };
  const load = async (track: TranslationTrack) => {
    try { await apply(track); close(); }
    catch (e) { setError(String(e)); }
  };
  const generate = async () => {
    if (token.current) return;
    setError("");
    setStatus("Preparing subtitles…");
    // getRandomValues also works in webviews without secure-context randomUUID.
    token.current = Array.from(crypto.getRandomValues(new Uint8Array(16)),
      (byte) => byte.toString(16).padStart(2, "0")).join("");
    const progress = new Channel<string>();
    progress.onmessage = setStatus;
    try {
      const request = {
        id, index, profile, token: token.current, language: language.trim(),
        source: selected ? { kind: fromAudio ? "audio" : "embedded", stream: selected.index } : { kind: "file", path },
      };
      const track = await invoke<TranslationTrack>("translate_subtitles", { request, progress });
      if (mounted.current) {
        if (track.warnings) {
          setCompleted(track);
          await apply(track);
        } else await load(track);
      }
    } catch (e) { setError(String(e)); }
    finally { token.current = null; setStatus(""); }
  };
  if (completed) return <Dialog title="Subtitles saved" close={close}>
    <p>Timing or reading speed may need attention on {completed.warnings} {completed.warnings === 1 ? "line" : "lines"}. The translation is saved on this Mac.</p>
    {error && <div role="alert">{error}</div>}
    <div className="dialog-actions">
      {error && <Button onClick={() => void load(completed)}>Try loading again</Button>}
      <Button className="shelf-primary" onClick={close}>Done</Button>
    </div>
  </Dialog>;
  return <Dialog title="Translate subtitles" close={close}>
    <div className="translation-options">
      {saved.length > 0 && <label>Saved on this Mac
        <select className="text-input" disabled={!!status} value="" onChange={(e) => void load(saved[Number(e.target.value)])}>
          <option value="" disabled>Load a translation without using OpenAI…</option>
          {saved.map((track, i) => <option key={track.url} value={i}>{track.name}</option>)}
        </select>
      </label>}
      {unavailable ? <p>{unavailable}</p> : <>
        <label>Source
          <select className="text-input" value={source} disabled={!!status} onChange={(e) => setSource(e.target.value)}>
            {[...subtitles, ...audio].map((s) => <option key={s.index} value={s.index}>
              {[s.codec_type === "audio" ? "Audio" : "Subtitles", "#" + s.index, s.tags?.title, s.tags?.language, s.codec_name].filter(Boolean).join(" · ")}
            </option>)}
            <option value="file">SRT or WebVTT file…</option>
          </select>
        </label>
        {source === "file" && <Button disabled={!!status} onClick={() => void pick()}>{path.split("/").pop() || "Choose subtitle file…"}</Button>}
        <label>Translate into
          <input className="text-input" disabled={!!status} value={language} maxLength={96} onChange={(e) => setLanguage(e.target.value)} />
        </label>
        <div className="translation-profile">
          <ProfileSelect label="Processing profile" value={profile} onChange={setProfile} disabled={!!status} />
        </div>
        <div className="translation-estimate">
          <strong>{estimate == null ? "Estimate unavailable for these models" : `Estimated cost · US$${Math.max(0.01, estimate).toFixed(2)}`}</strong>
          <p>{needsAudio
            ? `${transcript === "partial" ? "Resumes saved progress. " : ""}OpenAI receives speech clips (${prefs.transcriptionModel}) and text (${prefs.translationModel}). ${["whisper-1", "gpt-4o-transcribe-diarize"].includes(prefs.transcriptionModel) ? "Uses segment times." : "Speech timing is approximate."}`
            : `${fromAudio ? "Reuses the saved transcript." : "Keeps original timing."} Only text goes to OpenAI (${prefs.translationModel}).`}</p>
          <p>API charges vary with dialogue and retries.{estimate != null && " Estimate assumes 14 lines per minute for the full video."} Progress and transcripts are saved on this Mac. Repeat these settings to resume.</p>
        </div>
      </>}
      {status && <div role="status">{status}</div>}
      {error && <div role="alert">{error}</div>}
    </div>
    <div className="dialog-actions">
      <Button onClick={close}>{status ? "Stop and save progress" : "Close"}</Button>
      {!unavailable && <Button className="shelf-primary" onClick={() => void generate()}
        disabled={!!status || !language.trim() || language.trim().startsWith("sk-") || (!selected && !path)}>Translate</Button>}
    </div>
  </Dialog>;
}
