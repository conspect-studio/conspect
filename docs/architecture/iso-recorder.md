# ISO recording on the server (P0, R3, specification before code)

Status: **step 1 of section 10 is implemented (section 9); the rest is specification.** Builds on
[ADR-0037](../decisions/ADR-0037.md), [ADR-0067](../decisions/ADR-0067.md),
[ADR-0069](../decisions/ADR-0069.md) and [ADR-0070](../decisions/ADR-0070.md).
An ISO is a recording of one source on its own, before any mix.

## What exists today

- Settings for ISO and program recording (#580), a disk check (#925) and warnings
  (#923). Since step 1 the ISO settings are used, except retention and `byte_exact`;
  a program recording is still accepted and not written.
- Vision: text, objects and scene labels of a picture, up to 2 pictures a second per
  source, at most eight sources, with one alert phrase per monitor. Results are held in
  memory unless saved. One profile also finds faces; it does not say whose.
- Speech to text with speaker labels, at most four sources at once. It keeps the last
  100 segments in memory and never on disk.

## 1. What is recorded

Each source chooses one or more **renditions**, each with its own settings:

| Rendition | Content |
|---|---|
| Original | the source's packets, not re-encoded. The default |
| Mezzanine | re-encoded for editing |
| Proxy | small, for browsing and logging |

**Where the original comes from** is a setting, because the two ways differ:

- **As received:** a copy of the packets the picture's connection reads. No second
  connection. It has the picture's variant and its gaps: an HLS source opens the
  variant that suits its tile (`variant_height`), and after a picture that moved to
  another stream (`MovedPicture`) it opens again at the newest segment. This is the only
  way for sources with one sender or one permitted connection: RTSP cameras, SRT and
  RTMP listeners, UDP.
- **Best quality (HLS only):** a connection of its own to the highest variant. It is a
  second session: it can start at another segment and be served other ads than the
  picture, and it costs one more download per playlist. The status says that the file is
  not what was on air. Whether a second connection is allowed is for the operator to
  know; the engine cannot tell.

**Separate streams.** Video, each audio track, each subtitle track and data (SCTE-35,
timed ID3) can go into one file, into a file each, or both. Each separate file starts at
the same time zero, so they line up again in an editor.

## 2. Files

- Matroska (default), MPEG-TS or fragmented MP4. MOV for mezzanine.
- Audio as received, or PCM in WAV. Subtitles as received, and as WebVTT or SRT when
  they are text.
- A new file after a set length or size, at a key frame, and whenever streams, codec
  parameters or the clock change. Streams cannot be added to an open file.
- Names from a template: source, date, time, number, trigger, rendition. Every part is
  reduced to a safe alphabet.
- Next to each file a manifest: source, UTC start and end, original timestamps, streams,
  codecs, timecode with its origin, lost packets, reason for the start, SHA-256.
- A file is written as `.partial`, flushed to disk, then renamed. After a crash a
  `.partial` is kept, listed as incomplete and never deleted or finished by itself.
- Links are never followed out of the recording folder.

## 3. Storage and a full disk

- A folder per source and a default folder; several volumes, with a second one to
  continue on.
- Retention by age, size and number of files, for each source and for the whole folder.
  A recording can be locked against deletion.
- Before a recording starts the engine says how long the space lasts at the current rate.
- **When the disk gets full** the operator chooses for each source:
  1. stop recording and keep everything (default),
  2. delete the oldest recordings that are not locked, and go on,
  3. go on with the proxy only,
  4. go on on the second volume.
  In every case there is a warning well before, and the live output is not touched.
- Copy to S3-compatible storage after a file is closed, with checksum and a retry, and
  delete the local file only when the copy is confirmed and the policy says so.

## 4. Encoding

- Codec, size, frame rate, bitrate or quality, key frame interval, for each rendition.
  H.264 first; HEVC and AV1 where the hardware has them; FFV1 for lossless.
- ProRes and DNxHR need their own licence and encoder check before they are offered.
- An encoder for a recording is admitted after everything on air, and given up first
  when the machine runs short. That is reported, and the original goes on.

## 5. Recognition

Everything here is separate from the output clock and from the recorder: when it fails,
recording goes on.

- **Rate:** how many pictures a second are looked at, per source, from one every ten
  seconds to the limit of the hardware; and a higher rate while a trigger is active. Old
  pictures are skipped, never caught up. The limits of today (eight sources for pictures,
  four for speech) are raised only after measuring; a rule that finds no free place says
  so.
- **What:** text on screen, objects, scene labels, scene changes. Results about faces
  are never stored and never start anything.
- **Speech to text:** language, speaker labels, and a transcript with times.
- **Clock:** a result is stored with the source's epoch and timestamp, as the manifest
  has them, and never joined by wall time. A reconnect starts a new epoch.
- **Stored** with the recording: transcript as text, WebVTT and JSON, and recognition
  results with source time, confidence and model version. Searchable; a result opens the
  recording at that moment. Retention of its own, because text can be kept longer than
  pictures.

## 6. Triggers

A rule has a **condition**, for a **source or group**, and one or more **actions**.

Conditions:
- text on screen, as in a banner. Sets to start from: *breaking* ("BREAKING", "BREAKING
  NEWS"), *developing* ("DEVELOPING", "DEVELOPING STORY"), *live* ("LIVE", "HAPPENING
  NOW"), *alert* ("NEWS ALERT", "JUST IN", "URGENT", "SPECIAL REPORT", "EMERGENCY",
  "ELECTION ALERT"). Editable, in several languages;
- a word or phrase in speech or captions;
- an object, a scene change, silence, a black or frozen picture, a lost source;
- SCTE-35 or timed metadata, a schedule, a GPI input, an API call.

A text condition can be limited to part of the picture, needs a minimum confidence, and
has to be seen several times in a row. That keeps "breaking" in an advert or a crawl from
starting a recording. A rule has a cooldown, and can be run as a test that only logs.

Actions:
- start or stop a recording, including the time **before** the trigger from a buffer;
- raise the quality: a higher HLS variant, another camera profile, or a higher bitrate
  and size of a rendition, and return after a set time. A source that offers one quality
  can only have its re-encoding raised, not its picture improved;
- raise the recognition rate, lock the recording, set a marker, warn an operator, call a
  webhook.

The buffer before the trigger has to be longer than recognition takes: speech works in
windows of 3 s and is asked every 0.5 s.

A trigger never changes what is on air and never reopens the picture's connection. A
higher variant is a connection of its own. This keeps the rule of
[local speech](local-speech.md) and [fast vision](vision-fast.md) that a detection never
switches anything.

The log of a trigger holds the rule, the source and the time. The words and the picture
are kept with the recording, under its rights and retention, and not in the log. A
webhook gets the ids and the name of the rule, never the words, the picture, an address or
a path; it is signed, set by an administrator, and does not follow redirects.

## 7. Control

- Start, stop, split and mark, for one source, a group or all; a schedule; start with
  the engine. Off by default.
- Status: state and its reason, time, size, rate, space left, lost packets, last error.
- Rights for each source: who may record, watch, export and delete. Every one of these
  is logged. The status never shows a signed address or a path to someone without rights.
- A list of recordings with playback, search, export of a section, lock and delete.
  Search needs the same right as watching, so that a result does not tell others what was
  said. A playback address is for one person and one file and expires.
- Copies on S3 are private and encrypted, named without the source's address, and an
  upload that failed is removed. A copy that has gone missing counts as not copied.

## 8. Isolation and limits (invariants #1 and #10)

- Reader and writer threads of their own. The queue between them holds packets by shared
  reference and is bounded by count and bytes, with one limit for all recorders together.
  When it is full, packets are dropped to the next key frame and counted, and a new file
  begins. A reader never waits for a disk.
- A write to a dead disk cannot be interrupted. After 10 s without progress the writer
  counts as stuck and is reported. Its slot stays taken until the write returns, so there
  is never a second stuck writer for that source, and a write that returns after shutdown
  does not rename its file.
- Shutdown gives writers 2 s to close their files and then leaves `.partial` files.
- An armed deadline, an operator stop or a full disk always wins over a trigger.

## 9. The first step in detail

- **Where the packets come from.** The thread that reads the picture's connection sees
  every packet of it, also the sound, and keeps only the picture and one subtitle track.
  The recorder takes a shared reference (`clone_shared_ref`) of each packet before that
  choice. On that thread there is no look into the packet, no copy of its bytes, no lock
  and no wait: only a try to put it into the queue. Without a recording it costs one
  atomic load.
- **What "as received" means.** What the picture's connection delivered: for HLS the
  variant that suits the tile. When the sound is in a playlist of its own the recording has
  none until step 2, and the status says so.
- **Streams.** The picture and every sound track of the connection. Subtitles and data
  streams come with step 5, because Matroska cannot hold them all; the manifest names
  every stream that was not recorded.
- **Timestamps.** Every file starts at zero, with one shift for all its streams, so
  picture and sound keep their distance and no sound is lost between two files. The
  manifest holds the original time of the first packet of each stream.
- **Idle sources.** A recording holds a demand lease of its own, so it does not end when
  the last preview closes. Starting one on an idle source starts the source, and the reply
  says so.
- **When a file ends.** At the first key frame of the picture after the set length; when
  the connection ends; and when a picture timestamp goes back, or forward by more than
  10 s, which is what the engine already treats as a splice. Timestamps of the sound never
  end a file.
- **Checksum and flush** are the writer's work, before the rename.
- **API:** `POST /sources/{id}/recording/arm` and `/disarm`, `GET /sources/{id}/recording`.
  The right to the source is checked before anything is said about it. The `202` holds the
  state of the recording and no operation id: arming is done when the reply is sent, and
  what follows is in the state (`waiting`, `recording`, `disk_full`, `failing`, `stuck`).
- **Where files may go.** Only below the folder in `MULTIVIEW_RECORDING_ROOT`, which is set
  by who runs the server. Without it nothing is recorded, and arming says so. An API key
  can choose a folder inside it, never another one, and no part of it may be a link.
- **After a restart** a source with `iso.armed` in its settings records again. One that was
  armed over the API does not. A setting that cannot be carried out shows `refused` with
  the reason, and in the log.
- **Changed settings** are used from the next time the recording is armed. Deleting a source
  ends its recording and keeps its files.
- **Which sources:** RTSP, HLS, TS, SRT and RTMP. **Nothing is deleted yet:** until step 3
  the disk limits are what ends a recording.
- **A write that fails** ends the file: it gets its trailer and its name like any other,
  and `ended_by_error` in the manifest. When that fails too, it stays as `.partial`, and
  the next file is tried after 5 s.
- **After a stop that the disk does not finish** the state is `stuck`, and the source
  cannot be armed again until the write returns.
- **At the end of the engine** all recordings together get two seconds for their last
  files. What is not done by then stays as `.partial`.
- Sections 5 and 6 are not part of it.

## 10. Order of work

1. An armed recording that is not running is reported. Then: recorder as received for
   sources with their video and audio in one connection, files, manifest, disk check
   before every file, start and stop over the API.
2. Best quality for HLS, with separate audio playlists.
3. Retention, disk choices, second volume, space forecast.
4. The page: status, controls, list, playback.
5. Separate streams, subtitles, WAV.
6. Triggers on text, captions and schedule, with the buffer before the trigger and the
   raised quality.
7. Proxy and mezzanine.
8. Stored transcripts and recognition results, search.
9. S3 copy, search across sources, the remaining triggers.

Each step has tests with a full disk, a stuck disk and a lost source while an output is
on air that must not miss a frame. Step 1 proves this for the output clock only. The
count of new, skipped and repeated pictures for each output does not exist yet; no
recorder runs beside production outputs before it does and has been measured there.
