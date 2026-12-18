import { useCallback, useEffect, useId, useRef, useState, type JSX } from 'react';
import { Trans, useLingui } from '@lingui/react/macro';
import { z } from 'zod';
import { createApiClient } from '../api/client';
import { Button } from '../components/ui/button';
import { Input } from '../components/ui/input';
import { speakerPcm } from './SpeechAudio';

const speech = z.object({
  source: z.string(), active: z.boolean(), names: z.array(z.string()).default([]), dropped: z.number(),
  provider: z.string(), model: z.string(), error: z.string().nullish(),
  segments: z.array(z.object({
    utc_ms: z.int().min(0).max(8640000000000000), end_ns: z.string(), speaker: z.string(),
    text: z.string(), score: z.number(), identified: z.boolean(), ms: z.number(),
  })),
});
type Result = z.infer<typeof speech>;
type Action = { op: 'status' | 'start' | 'stop' | 'list' } | { op: 'forget'; name: string } | { op: 'enroll'; name: string; file: File };

function useSpeech(source: string) {
  const { t } = useLingui();
  const [data, setData] = useState<Result>();
  const [names, setNames] = useState<string[]>([]);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState('');
  const request = useRef<AbortController | null>(null);
  const changing = useRef(false);
  const run = useCallback(async (action: Action): Promise<boolean> => {
    const poll = action.op === 'status';
    if (changing.current || (poll && (document.hidden || request.current))) return false;
    request.current?.abort();
    const control = new AbortController();
    request.current = control;
    changing.current = !poll;
    if (!poll) { setBusy(true); setError(''); }
    let decoding = action.op === 'enroll';
    const timeout = window.setTimeout(() => { control.abort(); }, 15000);
    try {
      const body = action.op === 'enroll'
        ? { op: 'enroll' as const, name: action.name, consent: true, pcm: await speakerPcm(action.file) }
        : action;
      decoding = false;
      control.signal.throwIfAborted();
      const { response, data: raw } = await createApiClient().POST('/api/v1/speech/{id}', {
        params: { path: { id: source } }, body, signal: control.signal, cache: 'no-store',
      });
      if (request.current !== control) return false;
      if (!response.ok) {
        if (response.status === 401 || response.status === 403) {
          setData(undefined);
          setNames([]);
          setError(t`Speech access denied. Check your sign-in and permissions.`);
        } else if (response.status === 409 || response.status === 404) {
          setData(undefined);
          setNames([]);
          setError(t`Speech source or permissions changed. Refresh to check access.`);
        } else if ([429, 503].includes(response.status)) {
          setError(t`Speech is busy or unavailable. Try again.`);
        } else setError(t`Speech request failed. Check the source and request.`);
        return false;
      }
      const result = speech.parse(raw);
      if (result.source !== source) throw Error('source');
      setData(result);
      if (action.op !== 'status' || result.segments.length || result.names.length) setNames(result.names);
      setError('');
      return !result.error;
    } catch {
      if (request.current === control) setError(decoding
        ? t`Choose an uncompressed mono or stereo PCM WAV, 5–15 seconds, up to 12 MB.`
        : t`No current speech response. Check the connection and refresh.`);
      return false;
    } finally {
      window.clearTimeout(timeout);
      if (request.current === control) {
        request.current = null;
        changing.current = false;
        setBusy(false);
      }
    }
  }, [source, t]);
  useEffect(() => {
    function refresh() { void run({ op: 'status' }); }
    function visibility() {
      if (!document.hidden) refresh();
      else if (!changing.current) { request.current?.abort(); request.current = null; }
    }
    refresh();
    document.addEventListener('visibilitychange', visibility);
    return () => {
      document.removeEventListener('visibilitychange', visibility);
      request.current?.abort();
      request.current = null;
      changing.current = false;
    };
  }, [run]);
  useEffect(() => {
    if (!data || error) return;
    const timer = window.setInterval(() => { if (!document.hidden) void run({ op: 'status' }); }, data.active ? 1000 : 5000);
    return () => { window.clearInterval(timer); };
  }, [run, data, error]);
  return { run, data, names, error, busy };
}

function Enrollment({ names, run, busy }: { names: string[]; run: ReturnType<typeof useSpeech>['run']; busy: boolean }): JSX.Element {
  const { t } = useLingui();
  const [name, setName] = useState('');
  const [file, setFile] = useState<File>();
  const [consent, setConsent] = useState(false);
  const [forget, setForget] = useState('');
  const input = useRef<HTMLInputElement>(null);
  const id = useId();
  const validName = name.trim() !== '' && new TextEncoder().encode(name.trim()).length <= 64 && !/\p{Cc}/u.test(name);
  async function enroll() {
    if (!consent || !file || !validName) return;
    setConsent(false);
    if (await run({ op: 'enroll', name: name.trim(), file })) {
      setName(''); setFile(undefined);
      if (input.current) input.current.value = '';
    }
  }
  return <details onToggle={e => { if (e.currentTarget.open) void run({ op: 'list' }); }}>
    <summary className="cursor-pointer"><Trans>Speaker enrollment</Trans></summary>
    <fieldset disabled={busy} className="mt-2 grid gap-2">
      <p><Trans>Only admins can enroll or forget speakers. Use a clean recording of one consenting speaker. Enrolling sends the audio to this server to create a voice profile. Matches are estimates, not proof of identity.</Trans></p>
      <label htmlFor={`${id}-name`}><Trans>Speaker name</Trans></label>
      <Input id={`${id}-name`} value={name} maxLength={64} autoComplete="off" onChange={e => { setName(e.target.value); setConsent(false); }} />
      {name && !validName && <p role="alert"><Trans>Use a name of 1–64 UTF-8 bytes without control characters.</Trans></p>}
      <label htmlFor={`${id}-wav`}><Trans>Single-speaker WAV (5–15 seconds)</Trans></label>
      <Input id={`${id}-wav`} type="file" ref={input} accept=".wav,audio/wav" onChange={e => { setFile(e.target.files?.[0]); setConsent(false); }} />
      <label><input type="checkbox" checked={consent} onChange={e => { setConsent(e.target.checked); }} /> <Trans>I am authorized to upload this recording. The speaker gave informed consent to storing a voice profile and identifying their speech.</Trans></label>
      <Button type="button" size="sm" disabled={!file || !consent || !validName || busy} onClick={() => void enroll()}><Trans>Enroll speaker</Trans></Button>
      {names.map(person => <div key={person} className="flex flex-wrap items-center gap-2">
        <bdi>{person}</bdi>
        {person === forget ? <>
          <Button size="sm" type="button" variant="destructive" onClick={() => { setForget(''); void run({ op: 'forget', name: person }); }}><Trans>Confirm forgetting {person}</Trans></Button>
          <Button size="sm" type="button" variant="outline" onClick={() => { setForget(''); }}><Trans>Cancel</Trans></Button>
        </> : <Button size="sm" type="button" variant="outline" aria-label={t`Forget ${person}`} onClick={() => { setForget(person); }}><Trans>Forget</Trans></Button>}
      </div>)}
    </fieldset>
  </details>;
}

function Session({ source }: { source: string }): JSX.Element {
  const { data, names, run, busy, error } = useSpeech(source);
  const { t, i18n } = useLingui();
  const [query, setQuery] = useState('');
  const needle = query.trim().toLocaleLowerCase();
  const matches = data?.segments.filter(s => `${s.speaker} ${s.text}`.toLocaleLowerCase().includes(needle)).reverse() ?? [];
  const latency = data?.segments.at(-1)?.ms;
  const time = new Intl.DateTimeFormat(i18n.locale, { timeStyle: 'medium' });
  const score = new Intl.NumberFormat(i18n.locale, { maximumFractionDigits: 2 });
  return <div className="mt-2 grid min-w-0 gap-3 text-sm">
    <p><Trans>Transcription runs on the server until stopped, even after you close this page. Start only for authorized audio.</Trans></p>
    {error && <div role="alert">{error} <Button type="button" size="sm" variant="outline" disabled={busy} onClick={() => void run({ op: 'status' })}><Trans>Refresh speech</Trans></Button></div>}
    {data ? <>
      <div className="flex flex-wrap items-center gap-2">
        <Button type="button" size="sm" disabled={busy || Boolean(error && !data.active)} onClick={() => void run({ op: data.active ? 'stop' : 'start' })}>
          {data.active ? <Trans>Stop transcription</Trans> : <Trans>Start transcription</Trans>}
        </Button>
        <span role="status">{error ? <Trans>Status unavailable</Trans> : data.active ? <Trans>Transcribing</Trans> : <Trans>Stopped</Trans>}</span>
      </div>
      {data.error && <p role="alert">{data.error}</p>}
      <p className="text-xs break-words">{data.model && <>{data.model} · </>}{data.provider && <>{data.provider} · </>}<Trans>Dropped: {data.dropped}</Trans>{latency !== undefined && <> · <Trans>Inference: {latency} ms</Trans></>}</p>
      <Input type="search" value={query} aria-label={t`Search recent speech by speaker or text`} placeholder={t`Search recent speech by speaker or text`} onChange={e => { setQuery(e.target.value); }} />
      {matches.length ? <ol className="max-h-60 space-y-2 overflow-auto" aria-label={t`Recent speech, newest first`}>
        {matches.map(s => <li key={`${String(s.utc_ms)}:${s.end_ns}`} className="border-b pb-2 break-words">
          <div className="flex flex-wrap items-baseline gap-2 text-xs">
            <time dateTime={new Date(s.utc_ms).toISOString()}>{time.format(s.utc_ms)}</time>
            <strong><bdi>{s.speaker}</bdi></strong>
            {s.identified ? <span><Trans>Enrolled match</Trans> · {score.format(s.score)}</span> : <span><Trans>Anonymous</Trans></span>}
          </div>
          <p dir="auto">{s.text}</p>
        </li>)}
      </ol> : <p>{needle ? <Trans>No matching speech.</Trans> : <Trans>No recent speech.</Trans>}</p>}
      <Enrollment names={names} run={run} busy={busy} />
    </> : !error && <p role="status"><Trans>Checking speech status…</Trans></p>}
  </div>;
}

export function SpeechPanel({ source }: { source: string }): JSX.Element {
  const [open, setOpen] = useState(false);
  return <details className="min-w-0 rounded-md border p-3" onToggle={e => { setOpen(e.currentTarget.open); }}>
    <summary className="cursor-pointer text-sm font-medium"><Trans>Speech to text</Trans></summary>
    {open && <Session key={source} source={source} />}
  </details>;
}
