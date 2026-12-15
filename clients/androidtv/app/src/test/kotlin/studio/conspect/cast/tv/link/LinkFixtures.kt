package studio.conspect.cast.tv.link

/** NON-LIVE fixtures. Test source only: never compiled into the release runtime. */
object LinkFixtures {
    val studioA = InstanceOffer("inst-a", "Studio A", setOf(Right.SCREEN, Right.CAMERA, Right.MICROPHONE))
    val studioB = InstanceOffer("inst-b", "Studio B", setOf(Right.SCREEN))
    val offer = Offer("appr-1", "ops@example.test", "Example Org", listOf(studioA, studioB))
    val camera = SourceKey("inst-a", SourceKind.CAMERA)
    val mic = SourceKey("inst-a", SourceKind.MICROPHONE)
    val inventory = Inventory(
        listOf(LocalScreen("d0", "Built-in display", Availability.AVAILABLE)),
        setOf(SourceKind.CAMERA, SourceKind.MICROPHONE),
    )

    fun pending(): LinkState = LinkMachine.reduce(LinkState(), LinkEvent.OfferReceived(offer)).state
    fun reviewedAll(): LinkState =
        LinkMachine.reduce(pending(), LinkEvent.ItemsRevealed(offer.reviewItems().toSet())).state
    fun linked(): LinkState {
        val s = LinkMachine.reduce(reviewedAll(), LinkEvent.Accept).state
        return LinkMachine.reduce(s, LinkEvent.InventoryChanged(inventory)).state
    }
}

/** The review scroller regardless of any fixed header above it. */
fun scrollOf(root: android.view.View): android.widget.ScrollView {
    fun find(v: android.view.View): android.widget.ScrollView? =
        (v as? android.widget.ScrollView) ?: (v as? android.view.ViewGroup)?.let { g -> (0 until g.childCount).firstNotNullOfOrNull { find(g.getChildAt(it)) } }
    return find(root)!!
}
