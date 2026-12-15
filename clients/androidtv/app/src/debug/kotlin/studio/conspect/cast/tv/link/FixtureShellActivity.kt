package studio.conspect.cast.tv.link

/**
 * DEBUG ONLY, NON-LIVE. `am start -n .../.link.FixtureShellActivity --es scenario approval|pending|linked|sharing|denied`.
 * Proves presentation, never integration. Absent from the release variant.
 */
class FixtureShellActivity : ShellActivity() {
    private val scenario get() = intent?.getStringExtra("scenario") ?: "linked"
    override val captureAvailable get() = true
    override fun initiallyReviewing() = scenario == "approval"

    override fun initialState(): LinkState {
        val a = InstanceOffer("fx-a", "Studio A (fixture)", setOf(Right.SCREEN, Right.CAMERA, Right.MICROPHONE))
        val b = InstanceOffer("fx-b", "Studio B (fixture)", setOf(Right.SCREEN))
        val offer = Offer("fx-1", "ops@example.test", "Example Org (fixture)", listOf(a, b))
        val inv = Inventory(listOf(LocalScreen("d0", "Built-in display", Availability.AVAILABLE)),
            setOf(SourceKind.CAMERA, SourceKind.MICROPHONE))
        val grant = Grant(offer.account, offer.org, offer.instances)
        val cam = SourceKey("fx-a", SourceKind.CAMERA); val mic = SourceKey("fx-a", SourceKind.MICROPHONE)
        return when (intent?.getStringExtra("scenario") ?: "linked") {
            "approval", "pending" -> LinkState(offer = offer, inventory = inv)
            "sharing" -> LinkState(grant = grant, inventory = inv, selected = setOf(cam, mic),
                active = ActiveShare("fx-a", setOf(SourceKind.CAMERA, SourceKind.MICROPHONE)))
            "denied" -> LinkState(grant = grant, inventory = inv, denied = setOf(cam), selected = setOf(mic))
            else -> LinkState(grant = grant, inventory = inv)
        }
    }
}
