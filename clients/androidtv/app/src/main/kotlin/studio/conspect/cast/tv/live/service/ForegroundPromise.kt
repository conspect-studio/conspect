package studio.conspect.cast.tv.live.service

/**
 * The foreground-service promise (lead, by source reading): a service started with startForegroundService() must
 * call startForeground() within seconds, or Android 8+ throws ForegroundServiceDidNotStartInTime and kills the
 * process. Every start that reaches [LiveService] keeps it, whatever happens next. Pure.
 *
 * - [Typed]: the broadcast's own types (camera, microphone, playback): a real start or resume.
 * - [PromiseOnly]: nothing will be captured (no stored intent, a bad start, a permission revoked since the
 *   broadcast). The promise is kept with the mediaPlayback type, which is declared in the manifest and has no
 *   runtime prerequisite on Android 14+ (developer.android.com, foreground service types), then the service stops
 *   at once with [why] for the person. Below API 29 the untyped call is the contract.
 */
internal sealed class ForegroundPlan {
    data object Typed : ForegroundPlan()
    data class PromiseOnly(val why: String) : ForegroundPlan()

    companion object {
        /**
         * [intent] the broadcast the start is for (null: none stored, or the extra missing/unparsable);
         * [camera]/[mic] whether those runtime permissions are granted now.
         */
        fun of(intent: LiveIntent?, camera: Boolean, mic: Boolean): ForegroundPlan = when {
            intent == null -> PromiseOnly(NOTHING)
            intent.camera && !camera -> PromiseOnly(CAMERA_OFF)
            intent.mic && !mic -> PromiseOnly(MIC_OFF)
            else -> Typed
        }

        const val NOTHING = "Nothing to resume"
        const val CAMERA_OFF = "Camera permission off · turn it on to go live"
        const val MIC_OFF = "Microphone permission off · turn it on to go live"
    }
}
