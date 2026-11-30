# Cast receiver UI v2: screenshots

Captured by `tools/cast-proof/test-receiver-tracks.mjs --cases h` (`SHOTS=<dir>`): the real CAF receiver SDK, the engine's
receiver files and a synthetic Google TV remote, 1280x720. `before/` is the previous UI (origin/main at 29a98ffa0).
Files: 01 idle, 02 error (cause + next step), 03 audio, 04 subtitles (+style), 05 transport, 06 stats for nerds.

## Touch (smart displays)

The receiver sets `CastReceiverOptions.touchScreenOptimizedApp = true` (CAF reads it from the options or from `uiConfig`; see
[Optimize for Smart Displays](https://developers.google.com/cast/docs/web_receiver/optimize-smart-displays)), reads
`getDeviceCapabilities().touch_input_supported` to add `html.is-touch` (close button, touch hint line), and handles pointer events
itself: tap the picture or swipe up opens the sheet; tap a tab or row; swipe left/right changes tab (mirrored in RTL); swipe down
(at the top of a list) or tap outside closes; tap targets are `max(10-foot size, 48 px)`; nothing is visible at rest. CAF's own touch
controls stay hidden. Harness: `test-receiver-tracks.mjs --cases i` (synthetic touch pointer events).

### Cast Developer Console (app 8E05190C): what the owner must check

I found no per-app "touch screen support" tick box in the Cast SDK Developer Console or its documentation: touch behaviour is
declared by the receiver at run time (the option above) and by the device (`touch_input_supported`). The owner should only confirm:
1. The app type is *Custom Receiver* and the *Receiver Application URL* is the hosted receiver (https://cast.conspect.studio/...).
2. The app is **Published** (an unpublished app launches only on registered test devices; add the Nest Hub / smart display serial
   under *Devices* if the app is still in testing, then reboot the device).
3. No *Cast for Education / Guest mode* restrictions are enabled for the app.
If the display still shows the default player, the device is receiving the old hosted receiver: see the hosted-sync step of this PR.
