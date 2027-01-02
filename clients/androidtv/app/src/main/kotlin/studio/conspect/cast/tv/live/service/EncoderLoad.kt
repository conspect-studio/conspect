package studio.conspect.cast.tv.live.service

/**
 * A slow encoder (a weak phone, or the emulator's software AVC) is a device limit like heat: the camera offers more
 * frames than the encoder takes. Fed once a second with the frames refused for want of a free encoder input and the
 * frames offered.
 *
 * A spike is not an overload. A system stall (unlock, Home, leaving doze) makes the encoder refuse frames for a second
 * or two; dropping those frames is the right answer and costs nothing afterwards. Only a sustained overload, a busy
 * second in [sustainBusy] of the last [sustainWindowS] seconds, asks the governor for one step lower than the step in
 * force (at most LOWEST_RESOLUTION, never a lower frame rate: #1156). Lifted after [clearS] seconds of keeping up at the
 * lower step. Still overloaded at the lowest size: the frame rate is kept and [overloaded] says so (lead: shown on the
 * screen), never a step to a lower rate or to audio only. Pure.
 */
internal class EncoderLoad(
    private val limitPercent: Int = 10,
    private val sustainWindowS: Int = 10,
    private val sustainBusy: Int = 6,
    private val clearS: Int = 30,
) {
    private val recent = ArrayDeque<Boolean>()
    var floor = DeviceStep.FULL
        private set
    /** Busy seconds that did not amount to an overload (dropped frames only). */
    var spikes = 0L
        private set
    /** At the lowest size and still refusing frames (sustained): the screen says the phone cannot keep up. */
    var overloaded = false
        private set
    private var goodRun = 0

    /** [stepNow]: the step the encoder is running at. Returns the floor this cause asks for. */
    fun second(refused: Long, offered: Long, stepNow: DeviceStep): DeviceStep {
        val bad = offered > 0 && refused * 100 > limitPercent * offered
        recent.addLast(bad)
        if (recent.size > sustainWindowS) recent.removeFirst()
        when {
            recent.count { it } >= sustainBusy && stepNow < DeviceStep.LOWEST_RESOLUTION -> {
                floor = maxOf(floor, DeviceStep.entries[stepNow.ordinal + 1])
                recent.clear(); goodRun = 0
            }
            recent.count { it } >= sustainBusy -> { overloaded = true; recent.clear(); goodRun = 0 }
            bad -> { spikes++; goodRun = 0 }
            ++goodRun >= clearS && (floor > DeviceStep.FULL || overloaded) -> {
                if (overloaded) overloaded = false else floor = DeviceStep.entries[floor.ordinal - 1]
                goodRun = 0
            }
        }
        return floor
    }
}
