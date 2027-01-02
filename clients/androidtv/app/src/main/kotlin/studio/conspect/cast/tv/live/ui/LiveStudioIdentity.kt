package studio.conspect.cast.tv.live.ui

import studio.conspect.cast.tv.live.service.LiveIntent

internal fun otherLiveBroadcast(active: LiveIntent?, engine: String?, source: String?): LiveIntent? =
    active?.takeIf { it.engineId != engine || it.objectId != source }

internal fun liveStudioLabel(other: LiveIntent?, incomingName: String?): String =
    (if (other != null) other.destination else incomingName) ?: "Studio"
