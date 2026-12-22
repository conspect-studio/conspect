# Actual AVC metadata fixture

`libx264-64x64-idr.h264` is a real Annex-B encoder emission, not synthetic SPS/PPS data. Pure metadata tests read these exact bytes without a native encoder or executable dependency.

Generated with FFmpeg `7.1.5-0+deb13u1`:

```sh
ffmpeg -v error -f lavfi -i color=size=64x64:rate=25 -frames:v 1 \
  -c:v libx264 -preset ultrafast -tune zerolatency -f h264 \
  libx264-64x64-idr.h264
```

Length: 658 bytes. SHA-256:

```text
2dda6a1eb034c4601890735281bd44b7d1d14ede6abc4654eff06844821a383a
```

The feature-gated native integration test separately opens the repository's actual `VideoEncoder`, encodes a frame, and verifies the emitted SPS/PPS metadata. This fixture does not replace that native coverage.

The native test passed locally when this fixture was introduced. CI execution is required separately: the explicit `GPL FFmpeg encoder and output tests` job uses the published pinned GPL image and rejects a zero-test result. The default parser tests do not require that image or a native executable. A local pass is not a CI pass.

# Actual HEVC metadata fixture

`libx265-64x64-idr.h265` is a real Annex-B libx265 emission with the options the
engine's HEVC rendition encoders use (`tune=zerolatency`, `bf=0`, closed GOP):
VPS, SPS, PPS and one `IDR_N_LP` slice.

Generated with FFmpeg `7.1.5-0+deb13u1`:

```sh
ffmpeg -v error -f lavfi -i color=size=64x64:rate=25 -frames:v 1 \
  -c:v libx265 -preset ultrafast -tune zerolatency -bf 0 \
  -x265-params open-gop=0:info=0:log-level=error -pix_fmt yuv420p \
  -f hevc libx265-64x64-idr.h265
```

Length: 98 bytes. SHA-256:

```text
4528f4d37a5ab9abf6b8b75aea570de50ab5d6769ae1267bcd0fad8092c8388c
```
