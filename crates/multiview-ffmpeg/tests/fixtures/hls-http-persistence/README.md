# HLS connection-reuse fixture

Three short, audio-only MPEG-TS segments contain a synthetic 440 Hz AAC tone.
The integration test embeds the files; it does not need the FFmpeg CLI at runtime.

To regenerate the fixture in this directory:

```sh
ffmpeg -nostdin -v error -f lavfi -i 'sine=frequency=440:sample_rate=48000:duration=0.93' \
  -c:a aac -b:a 32k -f hls -hls_time 0.32 -hls_playlist_type vod \
  -hls_segment_filename 'seg%d.ts' audio.m3u8
```

Set `#EXT-X-TARGETDURATION:1` in the generated playlist; the CLI rounds the
subsecond segments down to a zero target duration.
