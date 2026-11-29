#!/bin/bash
# Live HLS fMP4 stream whose video flashes white and audio beeps for 100 ms at every whole second, in sync at the
# source (for test-avsync.mjs). usage: gen-avsync-stream.sh <separate|muxed> <outdir> <seconds> [seg seconds, 1]
set -euo pipefail
mode="${1:?separate|muxed}"; out="${2:?outdir}"; secs="${3:?seconds}"; seg="${4:-1}"
FFMPEG="${FFMPEG:-/usr/bin/ffmpeg}"; mkdir -p "$out"; cd "$out"
find . -maxdepth 1 -type f \( -name '*.m3u8' -o -name '*.m4s' -o -name '*.mp4' -o -name '*.tmp' \) -delete
V="color=c=black:s=640x360:r=30000/1001,drawbox=x=0:y=0:w=iw:h=ih:color=white:t=fill:enable='lt(mod(t,1),0.1)'"
A="sine=frequency=1000:sample_rate=48000,volume=enable='lt(mod(t,1),0.1)':volume=1:eval=frame,volume=enable='gte(mod(t,1),0.1)':volume=0:eval=frame"
ENC=(-c:v libx264 -preset veryfast -tune zerolatency -profile:v high -pix_fmt yuv420p -b:v 1M -g $((seg * 30)) -keyint_min $((seg * 30)) -sc_threshold 0 -bf 0 -c:a aac -b:a 128k -ac 2 -ar 48000)
flags="delete_segments+independent_segments+program_date_time"
common=(-hide_banner -loglevel error -nostdin -re -f lavfi -i "$V" -re -f lavfi -i "$A" -t "$secs" "${ENC[@]}" -map 0:v -map 1:a -f hls -hls_time "$seg" -hls_list_size 10 -hls_segment_type fmp4 -hls_flags "$flags")
if [ "$mode" = muxed ]; then
  exec "$FFMPEG" "${common[@]}" -master_pl_name master.m3u8 -hls_segment_filename "seg-%05d.m4s" -hls_fmp4_init_filename init.mp4 video.m3u8
fi
exec "$FFMPEG" "${common[@]}" -var_stream_map "v:0,agroup:aud,name:video a:0,agroup:aud,default:yes,name:audio" -master_pl_name master.m3u8 \
  -hls_segment_filename "seg-%v-%05d.m4s" -hls_fmp4_init_filename "init-%v.mp4" '%v.m3u8'
