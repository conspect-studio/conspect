# One program Opus rendition per WHEP pump (#153, R3)

The sharing key is implicit: one provider, one post-loudnorm stereo program tap,
one negotiated 48 kHz / 20 ms / 96 kbps rendition. Only the existing Program
and program-backed Output scopes with Opus get sinks. Never share across
providers, different mixes, Cast windows, private tracks or input/wall scopes.
Future format or source choices must partition the pump before joining it.

The dedicated encode thread owns the codec, partial PCM and sample counter.
After releasing driver state it snapshots eligible sinks from live media only,
drains at most the tap length observed at entry, and clones each immutable
encoded packet into independent depth-eight drop-oldest feeds. No per-peer
PCM queues, new engine locks, socket access or waits (#1/#7/#10). Late peers
start at the next emitted packet, possibly completing a partial frame of the
same public program, not at a replay or a new timestamp epoch. Per-peer RTP
transport and video clocks are unchanged. A disconnect can race one snapshot.

Drain even with no listeners; observing an empty audience drops the encoder
without flushing stale tails. First subsequent PCM lazily opens a fresh codec.
A failed open silences audio until that reset rather than spinning on each block;
video continues. Live audience replacement between snapshots is continuous.

Exercise real libopus decoding for continuous and late receivers, shared byte
identity and one successful open, stalled queue eviction, release, partial frames,
idle draining and clean reopen. Retain the simulated secure transport clock test.
