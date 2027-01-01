package studio.conspect.cast.tv.iso

import android.Manifest.permission.CAMERA
import android.Manifest.permission.RECORD_AUDIO
import android.content.Context
import android.content.pm.PackageManager.PERMISSION_GRANTED
import android.os.Handler
import android.os.Looper
import android.os.SystemClock
import android.view.Surface
import studio.conspect.cast.tv.iso.camera.IsoReason
import studio.conspect.cast.tv.iso.camera.IsoResult
import studio.conspect.cast.tv.iso.camera.LocalIsoRecorder
import studio.conspect.cast.tv.iso.store.IsoClipStore
import studio.conspect.cast.tv.iso.store.IsoTiming
import studio.conspect.cast.tv.iso.store.summary
import java.io.Closeable
import java.io.File
import java.util.concurrent.Executor
import java.util.concurrent.Executors
import java.util.concurrent.RejectedExecutionException

internal enum class IsoOutcome { SAVED, INTERRUPTED, FAILED, CANCELLED }

internal data class IsoState(
    val busy: Boolean = false,
    val active: Boolean = false,
    val recording: Boolean = false,
    val stopping: Boolean = false,
    val message: String = "Ready",
    val startedAtMillis: Long? = null,
    val microphone: Boolean = false,
    val outcome: IsoOutcome? = null,
    val clipId: String? = null,
)

internal class IsoStart(
    val cameraId: String,
    val microphone: Boolean,
    val output: File,
    val isForeground: () -> Boolean,
    val preview: Surface?,
    val displayRotation: Int = 0,
)

internal fun interface IsoStop {
    fun request(reason: IsoReason)
    /** Worker-safe; never true for file detachment alone or an uncertain camera close. */
    fun cameraClosedCleanly(): Boolean = false
    /** True only after latching both mic cutoffs with a surviving video consumer.
     * This does not establish physical sensor release or a successful file save. */
    fun stopDeniedMicKeepingVideo(): Boolean = false
    fun latestPeak(): Int? = null
    fun stopIsoKeepingLive(saved: (BothResult) -> Unit): Boolean = false
}

/** One local action with camera on both routes and microphone on the recording. Callbacks on main;
 * finished is terminal and must await all writers. No attach to a running ISO. */
internal fun interface BothCapture {
    fun open(cameraId: String, take: IsoClipStore.SharedTake, foreground: () -> Boolean, started: () -> Unit,
        writerFailed: () -> Unit, microphoneReleased: () -> Unit, finished: (BothResult) -> Unit): IsoStop
}

internal class BothResult(val video: IsoResult, val ready: Boolean, val mux: (File, File, File) -> Unit)

/** Main-thread API. The process owns the disk queue, export lane and recorder, never an Activity.
 * [disk] alone touches the store. [exports] may block on a document provider, so it must be a separate executor. */
internal class IsoController(
    openStore: () -> IsoClipStore,
    private val usableBytes: () -> Long,
    private val permitted: (Boolean) -> Boolean,
    private val now: () -> Long,
    private val disk: Executor,
    private val exports: Executor,
    private val main: Executor,
    private val later: Executor,
    private val audioCovered: (File) -> Boolean = ::audioCovered,
    private val micOnlyPermitted: () -> Boolean = { false },
    private val record: (IsoStart, () -> Unit, (IsoResult) -> Unit) -> IsoStop,
) {
    companion object {
        private const val STORAGE_TIMEOUT_MS = 3_000L
        private var instance: IsoController? = null

        @Synchronized fun get(context: Context): IsoController = instance ?: create(context.applicationContext)
            .also { instance = it }

        private fun create(app: Context): IsoController {
            val handler = Handler(Looper.getMainLooper())
            return IsoController(
                openStore = {
                    IsoClipStore(app.noBackupFilesDir, reserveBytes = IsoCapacity.RESERVE) { file, mic ->
                        IsoClipProbe.inspectForPublication(file, mic) != null
                    }
                },
                usableBytes = { app.noBackupFilesDir.usableSpace },
                permitted = { mic -> app.checkSelfPermission(CAMERA) == PERMISSION_GRANTED &&
                    (!mic || app.checkSelfPermission(RECORD_AUDIO) == PERMISSION_GRANTED) },
                micOnlyPermitted = { app.checkSelfPermission(RECORD_AUDIO) == PERMISSION_GRANTED },
                now = SystemClock::elapsedRealtime,
                disk = Executors.newSingleThreadExecutor(),
                exports = Executors.newSingleThreadExecutor(),
                main = Executor { handler.post(it) },
                later = Executor { handler.postDelayed(it, 1000) },
            ) { options, started, finished ->
                val recorder = LocalIsoRecorder.startForDisplay(
                    app, options.cameraId, options.output, options.isForeground, options.microphone,
                    onStarted = started, preview = options.preview, displayRotation = options.displayRotation, onFinished = finished,
                )
                object : IsoStop {
                    override fun latestPeak() = recorder.latestPeak()
                    override fun request(reason: IsoReason) = when (reason) {
                        IsoReason.STOPPED -> recorder.stop()
                        IsoReason.CANCELLED -> recorder.cancel()
                        IsoReason.PERMISSION_LOST -> recorder.permissionLost()
                        IsoReason.FOREGROUND_LOST, IsoReason.ERROR -> recorder.foregroundLost()
                    }
                }
            }
        }
    }

    // The first disk task recovers before any reserve. Retry failed initialization only before
    // the first successful open: no library operation can ever recover a live reservation.
    private val store by lazy { openStore().also { it.recover() } }
    init { disk.execute { runCatching { store } } }

    private val gate = TakeGate()
    private val observers = mutableSetOf<(IsoState) -> Unit>()
    private class Session(val take: TakeGate.Take) {
        var silentBoth: IsoClipStore.Reservation? = null
        var shared: IsoClipStore.SharedTake? = null
        var writerFailed = false
        // Camera workers read this only after a clean AudioRecord release on main.
        @Volatile var microphoneReleased = false
        @Volatile var isoFirst = false
        var liveClosed = false
        var disposition: IsoState? = null
        @Volatile var recorder: IsoStop? = null
        var requested: IsoReason? = null
        var lowSpace = false
        var storageUnavailable = false
        var checking = false
        var storage: StorageReading? = null
        var observedAt = 0L
        var disposing = false
    }
    private var session: Session? = null
    var state = IsoState()
        private set(value) {
            field = value
            observers.toList().forEach { if (state === value && it in observers) it(value) }
        }
    val busy get() = state.busy

    // Read-only telemetry: no observer churn, camera calls or disk access on the UI thread.
    fun latestPeak(): Int? = if (state.recording && state.microphone && permitted(true)) {
        session?.recorder?.latestPeak()
    } else null

    /** One observation: only freeBytes is a filesystem measurement. Use budgetBytes for countdowns. */
    data class StorageReading(val freeBytes: Long, val budgetBytes: Long)

    fun freshStorage(): StorageReading? = session?.takeIf {
        state.recording && storageFresh(it, now())
    }?.storage

    fun freshFreeBytes(): Long? = freshStorage()?.freeBytes

    fun observe(listener: (IsoState) -> Unit): () -> Unit {
        observers.add(listener)
        listener(state)
        return { observers.remove(listener) }
    }

    private fun <T> io(work: (IsoClipStore) -> T, done: (Result<T>) -> Unit) {
        disk.execute {
            val result = runCatching { work(store) }
            main.execute { done(result) }
        }
    }

    /**
     * The live rig's ISO take (#1070 (b)): reserved through this controller's single store on its disk worker, so
     * startup recovery has run first and never sees the rig's open output as a crashed take. [done] runs on main.
     */
    fun reserveForRig(microphone: Boolean, done: (Result<IsoClipStore.Reservation>) -> Unit) =
        io({ it.reserve(microphone, IsoCapacity.HEADROOM * 2) }, done)

    /** After the rig's muxer closed: publish (validated by [IsoClipProbe.inspectForPublication]) or keep incomplete. */
    fun publishForRig(id: String, clean: Boolean, done: (Result<IsoClipStore.Clip?>) -> Unit) =
        io({ it.publish(id, if (clean) IsoClipStore.Status.COMPLETE else IsoClipStore.Status.INTERRUPTED) }, done)

    /** Publish a fully drained low-space take with its truthful library status. */
    fun publishForRig(id: String, status: IsoClipStore.Status, done: (Result<IsoClipStore.Clip?>) -> Unit) =
        io({ it.publish(id, status) }, done)

    /** Library clients may list, read, export or delete. Do not retain the store or recover here. */
    fun <T> library(work: (IsoClipStore) -> T, done: (Result<T>) -> Unit) {
        if (busy) return done(Result.failure(IllegalStateException("Recorder busy")))
        state = state.copy(busy = true)
        io(work) {
            state = state.copy(busy = false)
            done(it)
        }
    }

    /**
     * [prepare] checks the take and opens its source on the disk queue. [transfer] runs on the export lane without
     * the store, so a slow or hung destination cannot delay the live rig's reserve or publish. The library stays busy
     * until the transfer ends: nothing can delete the source meanwhile. The source is always closed here.
     */
    fun <S : Closeable> export(prepare: (IsoClipStore) -> S, transfer: (S) -> Unit, done: (Result<Unit>) -> Unit) {
        if (busy) return done(Result.failure(IllegalStateException("Recorder busy")))
        state = state.copy(busy = true)
        fun finish(result: Result<Unit>) = main.execute {
            state = state.copy(busy = false)
            done(result)
        }
        disk.execute {
            val source = runCatching { prepare(store) }.getOrElse {
                finish(Result.failure(it))
                return@execute
            }
            try {
                exports.execute { finish(runCatching { source.use(transfer) }) }
            } catch (rejected: RejectedExecutionException) {
                runCatching { source.close() }
                finish(Result.failure(rejected))
            }
        }
    }

    /** Only from a local Record action. isForeground must be safe to read on the camera thread. */
    fun start(cameraId: String, microphone: Boolean, isForeground: () -> Boolean, preview: Surface? = null,
        displayRotation: Int = 0) {
        startSingleFile(cameraId, microphone, isForeground, preview, displayRotation, null)
    }

    /** No recording microphone. The secondary consumer enforces its own independent audio choice. */
    fun startSilentBoth(cameraId: String, isForeground: () -> Boolean, preview: Surface? = null,
        displayRotation: Int = 0,
        capture: (IsoStart, () -> Unit, (IsoResult) -> Unit) -> IsoStop): TakeStops? {
        return startSingleFile(cameraId, false, isForeground, preview, displayRotation, capture)
    }

    private fun startSingleFile(cameraId: String, microphone: Boolean, isForeground: () -> Boolean,
        preview: Surface?, displayRotation: Int, secondary: ((IsoStart, () -> Unit, (IsoResult) -> Unit) -> IsoStop)?): TakeStops? {
        if (busy) return null
        if (!isForeground() || !permitted(microphone) || cameraId.isBlank()) {
            state = failure("Check camera selection, permissions and foreground access")
            return null
        }
        val take = gate.begin(cameraId, microphone) ?: return null
        val current = Session(take)
        session = current
        state = IsoState(busy = true, active = true, microphone = microphone, message = "Starting…")
        io({ store ->
            val checkedAt = now()
            checkedAt to store.reserve(microphone, IsoCapacity.HEADROOM * 2)
        }) { result ->
            val reserved = result.getOrNull()
            if (reserved == null) {
                complete(current, failure("Cannot start: check free space and local storage"))
                return@io
            }
            val (checkedAt, reservation) = reserved
            current.observedAt = checkedAt
            if (!take.enabled() || !isForeground() || !permitted(microphone) || !storageFresh(current, now())) {
                dispose(current, reservation, null)
                return@io
            }
            val options = IsoStart(cameraId, microphone, reservation.file,
                { take.enabled() && isForeground() }, preview, displayRotation)
            try {
                if (secondary != null) current.silentBoth = reservation
                val handle = (secondary ?: record)(options, {
                    if (gate.started(take)) {
                        state = state.copy(recording = true, startedAtMillis = now(), message = "Recording")
                    }
                }, { dispose(current, reservation, it) })
                if (!current.disposing) {
                    current.recorder = handle
                    current.requested?.let(handle::request)
                    watch(current)
                }
            } catch (_: Exception) {
                dispose(current, reservation, null)
            }
        }
        return if (secondary != null) stopsFor(current) else null
    }

    private fun stopsFor(current: Session): TakeStops {
        var sharingStopped = false
        return TakeStops(
            recording = {
                when {
                    session !== current || !state.recording || !current.take.enabled() -> false
                    !sharingStopped -> stopIsoKeepingLive()
                    // Only explicit revocation of every selected secondary authorizes this path.
                    // A rejected handoff alone must never stop a surviving track.
                    else -> { stop(); true }
                }
            },
            lastSecondary = {
                sharingStopped = true
                if (session === current && current.isoFirst) stop()
            },
            all = { if (session === current) stop() },
        )
    }

    /** Separate local action, never a promotion of an existing take. The live adapter owns
     * its own revocation; losing that route must not invalidate the foreground ISO grant. */
    fun startBoth(cameraId: String, isForeground: () -> Boolean, capture: BothCapture): TakeStops? {
        if (busy) return null
        if (cameraId.isBlank() || !isForeground() || !permitted(true)) {
            state = failure("Check camera selection, permissions and foreground access")
            return null
        }
        val take = gate.begin(cameraId, true) ?: return null
        val current = Session(take)
        session = current
        state = IsoState(busy = true, active = true, microphone = true, message = "Starting…")
        io({ now() to it.reserveShared(IsoCapacity.HEADROOM * 2) }) { result ->
            val reservation = result.getOrNull()
            if (reservation == null) {
                complete(current, failure("Cannot start: check free space and local storage"))
                return@io
            }
            val (checkedAt, inputs) = reservation
            current.shared = inputs
            current.observedAt = checkedAt
            if (!take.enabled() || !isForeground() || !permitted(true) || !storageFresh(current, now())) {
                disposeBoth(current, null)
                return@io
            }
            try {
                // A clean stop invalidates the take, not actual access to pre-stop queued audio.
                val handle = capture.open(cameraId, inputs, { isForeground() && access(current, !current.microphoneReleased) }, {
                    if (gate.started(take)) state = state.copy(recording = true, startedAtMillis = now(), message = "Recording")
                }, { writerFailed(current) }, { microphoneReleased(current) }, { disposeBoth(current, it) })
                if (!current.disposing) {
                    current.recorder = handle
                    current.requested?.let(handle::request)
                    watch(current)
                }
            } catch (_: Exception) { disposeBoth(current, null) }
        }
        return stopsFor(current)
    }

    private fun microphoneReleased(current: Session) {
        if (session !== current || !current.isoFirst || current.liveClosed || current.microphoneReleased) return
        current.microphoneReleased = true
        state = state.copy(microphone = false)
    }

    /** A writer can fail before the user stops, or while draining a clean seal. Never
     * allow a late callback to detach a newer session or override a pending shutdown. */
    private fun writerFailed(current: Session) {
        if (session !== current || current.disposing || current.writerFailed) return
        current.writerFailed = true
        if (current.isoFirst || !current.take.enabled()) return
        if (!stopIsoKeepingLive()) request(IsoReason.ERROR)
    }

    /** Main-thread, one way. A later stop or cancel targets only the remaining consumers.
     * Keep the session until both file disposition and terminal source release. */
    fun stopIsoKeepingLive(): Boolean {
        val current = session ?: return false
        val silent = current.silentBoth
        if (!state.recording || (current.shared == null && silent == null) || current.isoFirst || !current.take.enabled()) return false
        val handle = current.recorder ?: return false
        if (!handle.stopIsoKeepingLive {
                if (silent == null) disposeBoth(current, it, terminal = false)
                else dispose(current, silent, it.video, terminal = false)
            }) return false
        current.isoFirst = true
        state = state.copy(recording = false, message = "Finalizing…")
        return true
    }

    private fun beginDisposition(current: Session, terminal: Boolean): Boolean {
        if (session !== current) return false
        if (terminal) {
            current.liveClosed = true
            current.recorder = null
            gate.stop()
            current.disposition?.let { complete(current, it); return false }
        }
        if (current.disposing) return false
        current.disposing = true
        state = state.copy(stopping = terminal || state.stopping, recording = false, message = "Finalizing…")
        return true
    }

    private fun finishDisposition(current: Session, next: IsoState) {
        current.disposition = next
        if (current.liveClosed) complete(current, next)
        else state = next.copy(busy = true, active = true, stopping = state.stopping,
            microphone = current.shared != null && !current.microphoneReleased)
    }

    private fun disposeBoth(current: Session, result: BothResult?, terminal: Boolean = true) {
        if (!beginDisposition(current, terminal)) return
        val inputs = checkNotNull(current.shared)
        val cancelled = !current.isoFirst && (current.requested == IsoReason.CANCELLED || result?.video?.reason == IsoReason.CANCELLED)
        val stopped = current.isoFirst || current.requested == IsoReason.STOPPED
        io({ clips ->
            if (cancelled || result == null) {
                clips.abandonShared(inputs, discard = true)
                return@io if (cancelled) IsoState(message = "Cancelled", outcome = IsoOutcome.CANCELLED)
                    else failure("No clip recorded")
            }
            val video = result.video
            if (!video.releaseConfirmed || video.output != inputs.video) return@io failure("Could not finalize local recording")
            if (current.writerFailed || !result.ready) {
                clips.abandonShared(inputs, discard = false)
                return@io failure("Could not finalize local recording")
            }
            try { clips.joinShared(inputs, IsoCapacity.HEADROOM, result.mux) }
            catch (failure: Exception) {
                clips.abandonShared(inputs, discard = false)
                throw failure
            }
            val status = when {
                current.lowSpace -> IsoClipStore.Status.LOW_SPACE
                !current.storageUnavailable && video.finalized && video.reason == IsoReason.STOPPED && stopped -> IsoClipStore.Status.COMPLETE
                else -> IsoClipStore.Status.INTERRUPTED
            }
            publish(clips, inputs.id, status, video, current)
        }) { outcome ->
            val next = outcome.getOrElse { failure("Could not finalize local recording") }
            finishDisposition(current, next)
        }
    }

    fun stop() = request(IsoReason.STOPPED)
    fun cancel() = request(IsoReason.CANCELLED)
    fun foregroundLost() = request(IsoReason.FOREGROUND_LOST)
    private fun access(current: Session, microphone: Boolean): Boolean {
        // Only a terminal camera callback can leave an audio-only survivor. Neither
        // a Stop video click nor publication of the file establishes that boundary.
        if (current.isoFirst && current.recorder?.cameraClosedCleanly() == true) return micOnlyPermitted()
        return permitted(microphone)
    }

    fun permissionsChanged() {
        val current = session ?: return
        if (!state.active || access(current, state.microphone) || !current.take.enabled()) return
        if (current.shared != null && state.microphone && (state.recording || current.isoFirst) &&
            permitted(false) && current.recorder?.stopDeniedMicKeepingVideo() == true) {
            if (current.isoFirst) return // Never retroactively fail an already detached file.
            current.writerFailed = true
            if (stopIsoKeepingLive()) return
        }
        request(IsoReason.PERMISSION_LOST)
    }

    private fun request(reason: IsoReason) {
        val current = session ?: return
        if (!current.take.enabled()) return
        current.requested = reason
        // Latch the real stop reason before invalidating the worker's foreground predicate.
        current.recorder?.request(reason)
        gate.stop()
        state = state.copy(stopping = true, recording = false, message = "Stopping…")
    }

    // A disk fault withdraws the recording branch, not independent live consent. Never
    // leave an unsafe writer running when a source cannot hand off or is still starting.
    private fun stopForStorage(current: Session, lowSpace: Boolean = false) {
        current.lowSpace = lowSpace
        current.storageUnavailable = !lowSpace
        if (!stopIsoKeepingLive()) stop()
    }

    // A queued probe isn't a fresh observation. Include the gap before it and main-thread
    // callback latency, not just time spent on disk. Stop at the first opportunity after expiry.
    private fun storageFresh(current: Session, at: Long) = at - current.observedAt in 0 until STORAGE_TIMEOUT_MS

    private fun watch(current: Session) {
        later.execute {
            if (!current.take.enabled() || current.isoFirst) return@execute
            val observedAt = now()
            if (!storageFresh(current, observedAt)) {
                stopForStorage(current)
                return@execute
            }
            watch(current)
            if (current.checking) return@execute
            current.checking = true
            io({ clips ->
                val free = usableBytes()
                val inputs = current.shared
                val budget = if (inputs == null) free else if (!clips.hasMuxRoom(inputs, 2 * IsoCapacity.HEADROOM)) 0L
                else {
                    // Each new byte also needs space in the final copy. Report an equivalent
                    // single-file budget to the existing countdown, never the raw free space.
                    val remaining = (free.coerceAtLeast(0) - inputs.video.length()).coerceAtLeast(0)
                    // Match hasMuxRoom's reserve plus two headrooms before dividing the surplus.
                    val extra = (remaining - inputs.audio.length()).coerceAtLeast(0) - IsoCapacity.STOP_AT - IsoCapacity.HEADROOM
                    IsoCapacity.STOP_AT + extra.coerceAtLeast(0) / 2
                }
                StorageReading(free, budget)
            }) { result ->
                if (!current.take.enabled() || current.isoFirst) return@io
                current.checking = false
                val available = result.getOrNull()
                if (available == null || !storageFresh(current, now())) {
                    stopForStorage(current)
                    return@io
                }
                current.observedAt = observedAt
                current.storage = available
                if (available.budgetBytes <= IsoCapacity.STOP_AT) stopForStorage(current, lowSpace = true)
            }
        }
    }

    private fun dispose(current: Session, reservation: IsoClipStore.Reservation, result: IsoResult?, terminal: Boolean = true) {
        if (!beginDisposition(current, terminal)) return
        val cancelled = !current.isoFirst && (current.requested == IsoReason.CANCELLED || result?.reason == IsoReason.CANCELLED)
        io({ clips ->
            val file = reservation.file
            if (result != null && result.output != file) return@io failure("Could not finalize local recording")
            // Stop success does not establish descriptor release. Leave the pending file
            // untouched for next-process recovery, unless the user explicitly discarded it.
            if (!cancelled && result?.releaseConfirmed == false) {
                return@io failure("Could not finalize local recording")
            }
            if (cancelled || result == null || file.length() == 0L) {
                // Only this coordinator owns this exact pending path. Unlinking a cancelled
                // output prevents its recovery even if a native descriptor is still open.
                // Never publish a cancelled take, even transiently, before deleting it.
                check(file.delete() || !file.exists())
                file.parentFile?.delete()
                if (cancelled) IsoState(message = "Cancelled", outcome = IsoOutcome.CANCELLED)
                else failure("No clip recorded")
            } else {
                val status = when {
                    current.lowSpace -> IsoClipStore.Status.LOW_SPACE
                    current.storageUnavailable -> IsoClipStore.Status.INTERRUPTED
                    !result.finalized || result.reason != IsoReason.STOPPED ||
                        (!current.isoFirst && current.requested != null && current.requested != IsoReason.STOPPED) -> IsoClipStore.Status.INTERRUPTED
                    reservation.microphone && !hasCoverage(file) -> IsoClipStore.Status.INTERRUPTED
                    else -> IsoClipStore.Status.COMPLETE
                }
                publish(clips, reservation.id, status, result, current)
            }
        }) { finishDisposition(current, it.getOrElse { failure("Could not finalize local recording") }) }
    }

    private fun publish(clips: IsoClipStore, id: String, status: IsoClipStore.Status, result: IsoResult,
        current: Session): IsoState {
        val clip = clips.publish(id, status) ?: return failure("Clip failed validation")
        // Timing is supplemental. A failed scan, storage exhaustion or crash must not
        // hide an already published original, nor invent clock data during recovery.
        result.clock?.let { sensor ->
            try {
                val media = IsoTiming.scan(clips.playbackFile(clip.id))
                clips.saveTiming(clip, IsoTiming(clip.id, current.take.cameraId, 30, sensor.summary(), media))
            } catch (_: Exception) {
                // Missing sidecar means no timing evidence. The MP4 remains unsynchronised.
            }
        }
        return when (status) {
            IsoClipStore.Status.LOW_SPACE -> IsoState(message = "Low space: partial clip available",
                outcome = IsoOutcome.INTERRUPTED, clipId = clip.id)
            IsoClipStore.Status.COMPLETE ->
                IsoState(message = "Saved locally", outcome = IsoOutcome.SAVED, clipId = clip.id)
            else -> IsoState(message = "Interrupted: partial clip available",
                outcome = IsoOutcome.INTERRUPTED, clipId = clip.id)
        }
    }

    // Keep playable bytes on uncertain coverage. The store still validates structure and consent.
    private fun hasCoverage(file: File) = try { audioCovered(file) } catch (_: Exception) { false }

    private fun failure(message: String) = IsoState(message = message, outcome = IsoOutcome.FAILED)
    private fun complete(current: Session, next: IsoState) {
        if (!gate.finished(current.take)) return
        session = null
        state = next
    }
}
