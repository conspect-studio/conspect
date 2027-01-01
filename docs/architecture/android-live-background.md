# Android live broadcast in the background (#1070)

Owner decision: nothing stops a broadcast except the user. Capture still starts only on the user's tap.
This note records the design, the permissions it adds, and the Play Console declarations it needs.
It is engineering justification, not policy or legal text.

## Release dependency

Connected Android publishing in [#1081](https://github.com/conspect-studio/conspect/pull/1081) requires the engine's `moq-publish` route from [#1168](https://github.com/conspect-studio/conspect/pull/1168).
Merge the engine change first. Before merging Android, verify publish and Return on the exact Android candidate against an isolated engine build that includes the route.
Deploy the compatible engine before releasing connected Android publishing. A lab fixture or an APK compile alone does not prove interoperability.

## Who stops a broadcast

| Event | Effect |
|---|---|
| Hold-to-stop in the app, or the notification's Stop and its confirm | Live stops. The ISO keeps recording until its own stop. |
| Android's Stop (task manager) or force-stop | Ends everything. The next launch shows "Stopped by you". |
| Low battery, not charging | At 15 %, use half-size video; at 10 %, use the lowest resolution. Warn at 15 %, 10 %, and 5 %. Battery level alone does not stop the broadcast or turn off video. |
| Android shuts down the phone | The broadcast ends. A battery shutdown can show "Ended: battery" on the next launch. |
| Lock, Home, app switch, recents swipe, rotation, activity death, low memory | Nothing stops. |
| Swiping the notification away | Re-posted at once; nothing stops. |
| Phone call, or another app takes the mic | If video is already flowing, it can continue. A connected mic-only broadcast sends silence. The mic returns when available unless the user muted it. |
| Heat | Reduce bitrate at moderate heat and resolution at severe or critical heat. Video keeps its configured frame rate. At Android's emergency or shutdown thermal status, the app switches to audio only. |
| Storage full | The ISO closes. Live continues. |
| Encoder, camera or audio error | Only that part restarts, at once and then with backoff, for as long as live runs. |
| Network loss or engine restart | The app retries the connection automatically while the broadcast is still running and has a usable session. |
| Sign-in refresh refused and session lost | Sending pauses. The app posts “Sign in to keep sending” and the Live screen shows “Sign in to resume live”. Sign in with the same account to recover the running broadcast. |
| Process killed by the system | "Broadcast interrupted · open Conspect". The alert opens the live screen and does not start a broadcast, regardless of elapsed time. The connection is not restored from disk. Reconnect to the studio and select **Go live** to broadcast again. |
| Named person codes (taken over, operator ended, member removed, right to send removed, engine unlinked, stopped elsewhere, organisation or account ended) | Sending pauses and the app shows the reason. If ISO recording is active, it continues. A new broadcast depends on studio access and a valid session. |

## Structure

- `LiveService` is a foreground service of types `camera|microphone|mediaPlayback`.
  - It is `exported=false` and `stopWithTask=false`.
  - It owns the camera, mic, encoders, publisher, return and ISO. Activities only bind to show a preview.
  - It is started with `startForegroundService` from the visible activity after the tap.
  - It takes a partial wake lock and a Wi-Fi low-latency lock while live.
  - It follows the default network and redials when the network changes.
- `LiveController` (pure, tested) decides the effects of every event.
- `LiveIntent` is persisted atomically. It holds no credential and no URL. A stop clears it when no capture remains, and opening a matching interruption alert clears the interrupted intent.
- `NotificationModel` (pure, tested) decides the notification text.
  - It never says Sending unless the engine confirms that media is arriving.
  - Lock-screen texts name no engine and no organisation.

## Permissions added to the manifest pin

| Permission | Why |
|---|---|
| `FOREGROUND_SERVICE` | The live service runs in the foreground. |
| `FOREGROUND_SERVICE_CAMERA` | Type `camera`: the picture keeps going while the app is not visible (Android 14+). |
| `FOREGROUND_SERVICE_MICROPHONE` | Type `microphone`: the mic keeps going while the app is not visible (Android 14+). |
| `FOREGROUND_SERVICE_MEDIA_PLAYBACK` | Type `mediaPlayback`: the programme return keeps playing in the background. |
| `MODIFY_AUDIO_SETTINGS` | Selects the audio route for programme return. |
| `POST_NOTIFICATIONS` | The ongoing live notification (state, Mute, Stop) and the interruption alert (Android 13+ runtime grant). |
| `WAKE_LOCK` | A partial wake lock while live, so Doze does not suspend the encoders. |
| `REQUEST_IGNORE_BATTERY_OPTIMIZATIONS` | The readiness check asks for the exemption. Without it, Doze and OEM battery managers stop long broadcasts. |

Not added:
- `READ_PHONE_STATE`: calls are detected from the audio mode and audio focus.
- `ACCESS_WIFI_STATE`: `WifiLock` needs only `WAKE_LOCK`.
- Location, contacts and media read permissions.

## Play Console declarations

1. **Foreground service types**
   - `camera` and `microphone`: the user starts a live broadcast to their own production engine. The broadcast must continue while they switch apps or lock the phone. It always shows an ongoing notification and stops only on their action.
   - `mediaPlayback`: the programme return plays while the app is in the background.
   - Each type needs a demo video showing the tap that starts it and the notification.
2. **`REQUEST_IGNORE_BATTERY_OPTIMIZATIONS`**: the core function is a long-running, user-initiated live stream that Doze would interrupt. The request is made once, from the readiness check, with an explanation. The user can decline and still broadcast.
3. **`POST_NOTIFICATIONS`**: the runtime request is made in the readiness check.
4. **Data safety**
   - Camera and microphone media are sent only to the engine that the user chose. Nothing is sent to third parties.
   - The local live intent stores engine and source IDs, an optional studio display name, start and heartbeat timestamps, media choices (including the optional camera ID), sending state, and battery and charging state. It contains no credentials or URLs.

## Proof

Emulator evidence is listed in the PR. Emulator results are not proof on physical phones. OEM battery managers in particular differ, and real phones remain unproven until tested.
