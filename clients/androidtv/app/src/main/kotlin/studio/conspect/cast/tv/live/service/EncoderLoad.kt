package studio.conspect.cast.tv.live.service

/**
 * A slow encoder (a weak phone, or the emulator's software AVC) is a device limit like heat: the camera offers more
 * frames than the encoder takes. Fed once a second with the frames refused for want of a free encoder input and the
 * frames offered. Over [limitPercent] % refused in [badSeconds] of the last [windowS] seconds asks for one step lower
 * than the step in force; the governor then holds that floor like any other cause, and lifts it [DeviceGovernor]'s
 * 60 s after the encoder kept up again at the lower step. Pure.
 */
internal class EncoderLoad(
    private val limitPercent: Int = 10,
    private val windowS: Int = 5,
    private val badSeconds: Int = 3,
    private val clearS: Int = 60,
) {
    private val recent = ArrayDeque<Boolean>()
    var floor = DeviceStep.FULL
        private set
    private var goodRun = 0

    /** [stepNow]: the step the encoder is running at. Returns the floor this cause asks for. */
    fun second(refused: Long, offered: Long, stepNow: DeviceStep): DeviceStep {
        val bad = offered > 0 && refused * 100 > limitPercent * offered
        recent.addLast(bad)
        if (recent.size > windowS) recent.removeFirst()
        if (recent.count { it } >= badSeconds && stepNow < DeviceStep.LOWER_RESOLUTION) {
            floor = maxOf(floor, DeviceStep.entries[stepNow.ordinal + 1])
            recent.clear(); goodRun = 0
        } else if (!bad) {
            if (++goodRun >= clearS && floor > DeviceStep.FULL) { floor = DeviceStep.entries[floor.ordinal - 1]; goodRun = 0 }
        } else goodRun = 0
        return floor
    }
}
