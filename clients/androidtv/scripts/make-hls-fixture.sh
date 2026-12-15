#!/usr/bin/env bash
# Regenerates scripts/fixtures/hls (#848): a 40 s synthetic, non-customer HLS feed with one video rendition, two audio
# renditions (eng 440 Hz, spa 880 Hz) and two WebVTT subtitle renditions. Everything comes from ffmpeg's own lavfi
# generators (test pattern and sine tones) plus the cue text below: no third-party or customer media.
# Needs ffmpeg with libx264 and aac. The committed files are the reference; fixture-manifest.json holds their digests
# and playback_fixture.py refuses to serve anything that does not match it.
set -euo pipefail
out="$(cd "$(dirname "$0")" && pwd)/fixtures/hls"
rm -rf "$out" && mkdir -p "$out"
cd "$out"
ffmpeg -hide_banner -loglevel error -y \
  -f lavfi -i "testsrc2=size=320x180:rate=12:duration=40" \
  -f lavfi -i "sine=frequency=440:sample_rate=44100:duration=40" \
  -f lavfi -i "sine=frequency=880:sample_rate=44100:duration=40" \
  -map 0:v -map 1:a -map 2:a \
  -c:v libx264 -preset veryfast -profile:v baseline -pix_fmt yuv420p -g 24 -keyint_min 24 -sc_threshold 0 -b:v 90k \
  -c:a aac -b:a 24k -ac 1 -fflags +bitexact -flags:v +bitexact -flags:a +bitexact \
  -f hls -hls_time 4 -hls_playlist_type vod -hls_flags independent_segments \
  -master_pl_name ffmaster.m3u8 -hls_segment_filename "%v_%03d.ts" \
  -var_stream_map "v:0 a:0 a:1" "%v.m3u8"
mv 0.m3u8 video.m3u8; mv 1.m3u8 audio_eng.m3u8; mv 2.m3u8 audio_spa.m3u8
for n in 0:video 1:audio_eng 2:audio_spa; do
  i="${n%%:*}"; name="${n##*:}"
  for f in ${i}_*.ts; do mv "$f" "${name}_${f#*_}"; done
  sed -i "s/^${i}_/${name}_/" "$name.m3u8"
done
rm -f ffmaster.m3u8
for l in eng:English spa:Spanish; do
  code="${l%%:*}"; word="${l##*:}"
  printf 'WEBVTT\n\n00:00:01.000 --> 00:00:38.000\nSynthetic fixture subtitle (%s)\n' "$word" > "sub_$code.vtt"
  printf '#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:40\n#EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-PLAYLIST-TYPE:VOD\n#EXTINF:40.0,\nsub_%s.vtt\n#EXT-X-ENDLIST\n' "$code" > "sub_$code.m3u8"
done
cat > master.m3u8 <<'M'
#EXTM3U
#EXT-X-VERSION:6
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="aud",NAME="English",LANGUAGE="eng",DEFAULT=YES,AUTOSELECT=YES,CHANNELS="1",URI="audio_eng.m3u8"
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="aud",NAME="Spanish",LANGUAGE="spa",DEFAULT=NO,AUTOSELECT=YES,CHANNELS="1",URI="audio_spa.m3u8"
#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID="sub",NAME="English",LANGUAGE="eng",DEFAULT=NO,AUTOSELECT=NO,URI="sub_eng.m3u8"
#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID="sub",NAME="Spanish",LANGUAGE="spa",DEFAULT=NO,AUTOSELECT=NO,URI="sub_spa.m3u8"
#EXT-X-STREAM-INF:BANDWIDTH=160000,AVERAGE-BANDWIDTH=140000,CODECS="avc1.42c00b,mp4a.40.2",RESOLUTION=320x180,FRAME-RATE=12.000,AUDIO="aud",SUBTITLES="sub"
video.m3u8
M
python3 - <<'P'
import hashlib, json, pathlib
files = sorted(p for p in pathlib.Path('.').iterdir() if p.is_file())
manifest = {p.name: hashlib.sha256(p.read_bytes()).hexdigest() for p in files}
pathlib.Path('../fixture-manifest.json').write_text(json.dumps(manifest, indent=2) + "\n")
P
