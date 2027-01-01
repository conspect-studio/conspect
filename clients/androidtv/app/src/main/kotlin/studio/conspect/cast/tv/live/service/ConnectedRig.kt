package studio.conspect.cast.tv.live.service

import android.content.Context
import android.hardware.camera2.CameraCharacteristics
import android.hardware.camera2.CameraManager
import android.os.SystemClock
import studio.conspect.cast.tv.live.media.LiveVideoConfig
import studio.conspect.cast.tv.live.moq.MoqPublisher
import studio.conspect.cast.tv.live.moq.MoqTls
import studio.conspect.cast.tv.live.session.EnginePlayLeases
import studio.conspect.cast.tv.live.session.Lease
import studio.conspect.cast.tv.live.session.LeaseSource
import studio.conspect.cast.tv.live.session.LeaseRefused
import studio.conspect.cast.tv.live.session.LegFailure
import studio.conspect.cast.tv.live.session.EnginePublishLeases
import studio.conspect.cast.tv.live.session.HttpsEngineHttp
import studio.conspect.cast.tv.live.session.PersonReason
import studio.conspect.cast.tv.live.session.RenewOutcome
import studio.conspect.cast.tv.live.account.ConnectedPublish
import studio.conspect.cast.tv.live.account.AccountRefused

/**
 * What the connected flow hands the live service for one broadcast: where to publish and with which session
 * credential. Never persisted, never logged ([toString] names nothing); after a process kill the user signs the
 * resume in again through the connected flow, which sets a fresh destination.
 */
internal class LiveDestination(
    val engineBaseUrl: () -> String,
    val sourceId: String,
    val sessionToken: () -> String,
    val tls: MoqTls = MoqTls(),
    /** A fresh grant and engine session (the connected flow's [ConnectedPublish.renew]); runs off the rig thread. */
    val renew: (() -> Pair<RenewOutcome, PersonReason?>)? = null,
    /** The engine's return output for this source (the mix-minus that excludes it), or null: no return offered. */
    val returnLeases: (() -> LeaseSource)? = null,
    val onPublishHeld: (() -> Unit)? = null,
    val sourceGrants: studio.conspect.cast.tv.live.account.PublishObject? = null,
    val accountOwner: String? = null,
) {
    override fun toString() = "LiveDestination(<redacted>)"

    companion object {
        /** The connected flow's session for [publish]: its base URL and token move with every renewal. */
        fun of(publish: ConnectedPublish) = LiveDestination({ checkNotNull(publish.engineBaseUrl) }, publish.publish.id,
            publish::sessionToken, renew = publish::renew,
            onPublishHeld = { LiveConnection.discardForStart(publish) },
            sourceGrants = publish.publish,
            accountOwner = publish.owner,
            returnLeases = publish.engine.returnFor(publish.publish.id)?.let { output ->
                val leases = object : LeaseSource {
                    // Overlapping renewals must release each lease at its original address with its own session.
                    private val owners = java.util.concurrent.ConcurrentHashMap<Lease, EnginePlayLeases>()
                    private var current: EnginePlayLeases? = null
                    @Synchronized override fun acquire(): Lease {
                        val source = current ?: run {
                            val (base, play) = try {
                                publish.openReturn(output.id)
                            } catch (e: AccountRefused) {
                                val failure = LegFailure.fromHttp(e.status, e.problem)
                                // An unnamed account refusal must not renew the live publish session.
                                throw LeaseRefused(when (failure) {
                                    is LegFailure.SessionAuth, LegFailure.SessionEnded -> LegFailure.Network("Return access unavailable")
                                    else -> failure
                                })
                            }
                            EnginePlayLeases(HttpsEngineHttp(null), base, output.id, { play.token }, SystemClock::elapsedRealtime)
                                .also { current = it }
                        }
                        try {
                            return source.acquire().also { owners[it] = source }
                        } catch (e: LeaseRefused) {
                            // Preserve the person hold, but do not reuse the rejected credential on an explicit toggle.
                            if (e.failure is LegFailure.PersonNeeded) current = null
                            if (e.failure is LegFailure.SessionAuth || e.failure == LegFailure.SessionEnded) {
                                current = null
                                // Retry on the Return leg's backoff, not by renewing the publish session.
                                throw LeaseRefused(LegFailure.Network("Return session expired"))
                            }
                            throw e
                        }
                    }
                    override fun release(lease: Lease) { owners.remove(lease)?.release(lease) }
                }
                val factory: () -> LeaseSource = { leases }
                factory
            })
    }
}

/**
 * The real rig: phone camera (back camera, else the first) and microphone into the encoders and a MoQ publisher
 * against the engine's publish leases. 1280x720 at 30 fps, 2.5 Mbit/s; the device governor and encoder load step it
 * down. Installed by the connected flow through [LiveService.rigFactory].
 */
internal object ConnectedRig {
    val DEFAULT = LiveVideoConfig(1280, 720, 30, 2_500_000)

    fun factory(destination: LiveDestination, cfg: LiveVideoConfig = DEFAULT):
        (Context, LiveIntent, () -> Unit) -> MediaRig = { context, intent, changed ->
        // The base URL is read at each call: a renewal may land on the engine's new address.
        // Lease receipt times must share the publisher and return player's monotonic time base.
        val leases = EnginePublishLeases(HttpsEngineHttp(null), destination.engineBaseUrl, destination.sourceId,
            destination.sessionToken, SystemClock::elapsedRealtime)
        val cams = cameraList(context.getSystemService(CameraManager::class.java))
        val cameraId = intent.cameraId?.takeIf { id -> cams.any { it.id == id } } ?: CameraChoice.initial(cams)
        val camera = if (intent.camera || intent.iso) cameraId?.let { CameraVideoSource(context, it) } else null
        val mic = if (intent.mic) MicAudioSource(context) else null
        LiveRig(camera, mic, cfg, { v, a, asc, key, onView, spec ->
            MoqPublisher(leases, destination.tls, wantVideo = v, wantAudio = a, videoHint = cfg.width to cfg.height, videoFormat = spec.format, videoConfig = spec.videoConfig, currentSize = spec.currentSize,
                audioConfig = asc, quality = null, requestKeyframe = key, applyQuality = {}, onView = onView)
        }, changed, renewSession = destination.renew?.let { renew -> { done ->
            // Network calls: on their own thread, never the rig's.
            Thread({ val (o, p) = renew(); done(o, p) }, "live-renew").start()
        } }, returnFor = destination.returnLeases?.let { leasesForReturn -> { changed2 ->
            MoqReturnLeg(context, leasesForReturn(), destination.tls, changed2)
        } }, isoFor = cameraId?.let { id -> RigIso(context) { camera?.cameraId ?: id } },
            onPublishHeld = destination.onPublishHeld,
            sourceGrants = destination.sourceGrants,
            accountOwner = destination.accountOwner).also { rig -> LiveConnection.onSignedIn = rig::signedIn }
    }
}

/**
 * The connected flow's open publish session for this process, in memory only. The connected flow sets it after
 * [ConnectedPublish.open] succeeded and then opens the live screen with the same engine and object; the live screen
 * installs the rig from it at Go live. Gone after a process kill: the resume tap then needs the connected flow again.
 */
internal object LiveConnection {
    private val selection = java.util.concurrent.atomic.AtomicReference<ConnectedPublish?>()
    var current: ConnectedPublish?
        get() = selection.get()
        set(value) { selection.set(value) }

    /** A held rig keeps its own session; only discard that exact selection for a future Go live. */
    fun discardForStart(owner: ConnectedPublish) { selection.compareAndSet(owner, null) }
    /** The signed-in account's tokens (set by the sign-in screen), for the 30-day chain warning. */
    @Volatile var account: studio.conspect.cast.tv.live.account.AccessTokens? = null
    fun chain(): studio.conspect.cast.tv.live.account.ChainAge.Status? = account?.chain()
    /** Hooks of the running rig, so a sign-in completed on any screen reaches its supervisor. */
    @Volatile internal var onSignedIn: (() -> Unit)? = null
    @Volatile private var connectedFactory: ((Context, LiveIntent, () -> Unit) -> MediaRig)? = null

    /** Resolve the destination for a new broadcast without displacing an existing, running broadcast's rig. */
    fun installForStart(engineId: String, objectId: String): Boolean {
        if (isConnecting(engineId, objectId)) return false
        if (LiveService.activeBroadcast) return LiveService.rigFactory != null
        val current = LiveService.rigFactory
        if (current != null && current !== connectedFactory) return true // deliberate lab/test factory
        return installFor(engineId, objectId)
    }

    /** The account of the rig that is running now, not of [current], which a later connection may have replaced. */
    val runningOwner: String? get() = LiveService.activeRig?.accountOwner

    // Main thread only, like the service's installForStart → StartMedia transition. Never lock across HTTP.
    private val connecting = mutableSetOf<Pair<String, String>>()
    fun isConnecting(engineId: String, objectId: String): Boolean = (engineId to objectId) in connecting

    /** Redemption may displace the old session even if the screen closed or the reply was lost. */
    private fun discardSuperseded(engineId: String, objectId: String) {
        val old = current ?: return
        if (old.engine.engineId == engineId && old.publish.id == objectId) discardForStart(old)
    }

    fun beginConnect(engineId: String, objectId: String): Boolean =
        !isRunningSource(engineId, objectId) && connecting.add(engineId to objectId)

    /** Complete the main-thread handoff even if the account screen has gone. The caller closes any unused session. */
    fun endConnect(engineId: String, objectId: String, opened: ConnectedPublish?, unknown: Boolean, screenCurrent: Boolean) {
        connecting.remove(engineId to objectId)
        if (opened != null && screenCurrent) current = opened
        else if (opened != null || unknown) discardSuperseded(engineId, objectId)
    }

    /** Opening another session for this exact source would take over the running rig, even before Go live. */
    fun isRunningSource(engineId: String, objectId: String): Boolean {
        val active = LiveService.activeIntent ?: return false
        return active.engineId == engineId && active.objectId == objectId
    }

    /** The person signed in again (interactive sign-in finished): renew and resume what was held, no tap. */
    fun signedIn() { onSignedIn?.invoke() }

    /** Install the real rig for [engineId]/[objectId] if the connected flow opened that session. */
    fun installFor(engineId: String, objectId: String): Boolean {
        val c = current ?: return false
        if (c.engine.engineId != engineId || c.publish.id != objectId || c.engineBaseUrl == null) return false
        // Another account's selection never starts a broadcast. Lock-free: this runs on the UI thread.
        if (c.owner != null && c.owner != account?.currentSubject) return false
        val factory = ConnectedRig.factory(LiveDestination.of(c))
        connectedFactory = factory
        LiveService.rigFactory = factory
        return true
    }
}
