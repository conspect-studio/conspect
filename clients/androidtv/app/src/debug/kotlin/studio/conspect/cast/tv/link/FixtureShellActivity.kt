package studio.conspect.cast.tv.link

/**
 * DEBUG ONLY, NON-LIVE. `am start -n .../.link.FixtureShellActivity --es scenario approval|pending|linked|sharing|denied|receive-approval|receive-linked|camera-only|unavailable`.
 * Deferred (not faked): Stop -> Stopped -> fresh setup, and offline Forget, need the live runtime.
 * Proves presentation, never integration. Absent from the release variant.
 */
class FixtureShellActivity : ShellActivity() {
    private val scenario get() = intent?.getStringExtra("scenario") ?: "linked"
    override val captureAvailable get() = true
    override val simulated get() = true
    override fun initiallyReviewing() = scenario == "approval" || scenario == "receive-approval"

    override fun initialState(): LinkState {
        val a = InstanceOffer("fx-a", "Studio A (fixture)", setOf(Right.SCREEN, Right.CAMERA, Right.MICROPHONE))
        val b = InstanceOffer("fx-b", "Studio B (fixture)", setOf(Right.SCREEN))
        val offer = Offer("fx-1", "ops@example.test", "Example Org (fixture)", listOf(a, b))
        val inv = Inventory(listOf(LocalScreen("d0", "Built-in display", Availability.AVAILABLE)),
            setOf(SourceKind.CAMERA, SourceKind.MICROPHONE))
        val grant = Grant(offer.account, offer.org, offer.instances)
        val cam = SourceKey("fx-a", SourceKind.CAMERA); val mic = SourceKey("fx-a", SourceKind.MICROPHONE)
        val ra = InstanceOffer("fx-r1", "Receive A (fixture)", setOf(Right.SCREEN))
        val rb = InstanceOffer("fx-r2", "Receive B (fixture)", setOf(Right.SCREEN))
        val ro = Offer("fx-2", "ops@example.test", "Example Org (fixture)", listOf(ra, rb))
        val rGrant = Grant(ro.account, ro.org, ro.instances)
        return when (intent?.getStringExtra("scenario") ?: "linked") {
            "approval", "pending" -> LinkState(offer = offer, inventory = inv)
            "sharing" -> LinkState(grant = grant, inventory = inv, selected = setOf(cam, mic),
                active = ActiveShare("fx-a", setOf(SourceKind.CAMERA, SourceKind.MICROPHONE)))
            // Receive-only: no sensor rights, so no source controls or Start can appear.
            "receive-approval" -> LinkState(offer = ro, inventory = inv)
            "receive-linked" -> LinkState(grant = rGrant, inventory = inv)
            // Camera chosen, microphone left off: the first-slice Start path.
            "camera-only" -> LinkState(grant = grant, inventory = inv, selected = setOf(cam))
            // Hardware absent on this device: both sources truthfully unavailable.
            "unavailable" -> LinkState(grant = grant, inventory = Inventory(inv.screens, emptySet()))
            "denied" -> LinkState(grant = grant, inventory = inv, denied = setOf(cam), selected = setOf(mic))
            else -> LinkState(grant = grant, inventory = inv)
        }
    }
}
