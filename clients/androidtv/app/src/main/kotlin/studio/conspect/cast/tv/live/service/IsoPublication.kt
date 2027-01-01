package studio.conspect.cast.tv.live.service

import studio.conspect.cast.tv.iso.store.IsoClipStore.Status

internal fun shouldAlertIsoSave(operatorStop: Boolean, published: Boolean) = operatorStop && !published

// Lost encoded pictures can break dependent frames until the next keyframe. A clean file close
// does not restore those pictures or any missing audio. Keep the take but flag the gap.
internal fun isoPublicationStatus(requested: Status, finished: Boolean, startupComplete: Boolean, soundLost: Boolean,
    pictureGap: Boolean = false): Status =
    if (!finished || !startupComplete || soundLost || pictureGap) Status.INTERRUPTED else requested
