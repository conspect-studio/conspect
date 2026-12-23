# Source colour at ingest (design note)

Issue #310. Invariant #8: detect the colour of a source, convert it once, then tag. Follows ADR-C001 and ADR-C002.

## Problem

Every decoded tile was labelled with the canvas colour (BT.709, limited range) without looking at the source. BT.601 sources (SD video, MJPEG cameras, RGB images) were shown with the wrong matrix, and full-range pixels with the wrong levels.

Correcting only the label would not do:

- The decoder reported the colour of the source, not of the pixels it hands out. Its own conversion to NV12 already makes RGB BT.601 limited, and the `yuvj` formats limited.
- Direct routes and routed layouts copy tiles into the output, and hold or replace a tile of another colour. The JPEG and WebRTC previews read tiles as canvas pixels.

## Decision

- **The decoder reports the pixels it hands out.** `color_after_nv12` states what the conversion did to the matrix and range.
- **Missing tags are filled in by the size of the source** (ADR-C002), also when the decoder or the tile is smaller.
- **Ingest converts matrix and range on the tile,** after scaling, and then labels it with the canvas colour. That label is now true for both, so everything that reads tiles gets canvas pixels, without a change of its own.
- **The compositor sees canvas pixels,** so it converts nothing a second time.

Matrix and range work on the encoded values, before the transfer curve. So doing them at ingest gives what the compositor's first steps would, within the rounding of 8 bits. The conversion is fixed point on the CPU, on the decode thread of the source. Sources that already match are not touched. On the build host it takes 0.4 ms for a 640x360 tile, 2.8 ms for 1920x1080 and 11 ms for 3840x2160, for each frame of a source that needs it.

## Limits

- **HDR and BT.2020 sources are left as they were:** labelled as canvas pixels. They need tone mapping (ADR-C005), which is not there yet.
- **SD primaries are not converted.** BT.601 and BT.709 primaries are close; the shift that is left is small next to the matrix error. The label says BT.709.
- **Untagged video of 480, 486 or 576 lines, less than 1280 wide, is taken as BT.601,** as players do. A low rung of an HD channel that is BT.709 but does not say so will be shifted. There is no setting per source yet.
- **Full range without a tag cannot be seen.** It is taken as limited.
- Values beyond the canvas range are clipped.
- NDI has its own path and label, and is not covered.
