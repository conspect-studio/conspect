package studio.conspect.cast.tv

import android.app.Application
import android.graphics.Rect
import android.text.Spanned
import android.text.style.ImageSpan
import android.view.View
import android.view.ViewGroup
import android.widget.TextView
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.annotation.Config
import org.robolectric.annotation.GraphicsMode

/** The idle screen (#844), inflated and laid out as on a 1080p xhdpi TV (960x540 dp). */
@RunWith(RobolectricTestRunner::class)
@GraphicsMode(GraphicsMode.Mode.NATIVE)
@Config(sdk = [35], application = Application::class, qualifiers = "w960dp-h540dp-land-television-xhdpi")
class IdleScreenTest {
    private val nbsp = '\u00a0'

    private fun screen(fontScale: Float = 1f): ViewGroup {
        RuntimeEnvironment.setFontScale(fontScale)
        val root = IdleScreen.create(RuntimeEnvironment.getApplication()) as ViewGroup
        root.measure(
            View.MeasureSpec.makeMeasureSpec(1920, View.MeasureSpec.EXACTLY),
            View.MeasureSpec.makeMeasureSpec(1080, View.MeasureSpec.EXACTLY),
        )
        root.layout(0, 0, 1920, 1080)
        return root
    }

    private fun all(view: View): List<View> =
        listOf(view) + ((view as? ViewGroup)?.let { g -> (0 until g.childCount).flatMap { all(g.getChildAt(it)) } } ?: emptyList())

    private fun texts(root: View) = all(root).filterIsInstance<TextView>()

    private fun spoken(view: TextView) = view.text.toString().replace(nbsp, ' ').replace(Regex(" +"), " ")

    private val copy = listOf(
        "Conspect",
        "Cast to this TV",
        "Use a supported browser on the same network as this TV",
        "1",
        "Open Conspect in your browser",
        "2",
        "Select Cast, then choose what to show",
        "3",
        "Select Choose a TV\u2026 and pick this TV",
        "Version ${BuildConfig.VERSION_NAME}",
    )

    @Test
    fun saysExactlyTheApprovedCopyInReadingOrder() {
        val views = texts(screen())
        assertEquals(copy, views.map(::spoken))
        // TalkBack otherwise orders by position and would read "1 2 3" before the instructions.
        views.zipWithNext { before, after ->
            assertTrue("${spoken(after)} needs an id", before.id != View.NO_ID)
            assertEquals(spoken(after), before.id, after.accessibilityTraversalAfter)
        }
    }

    @Test
    fun offersNothingToFocusOrClick() {
        all(screen()).forEach {
            assertFalse(it.toString(), it.isFocusable)
            assertFalse(it.toString(), it.isClickable)
            assertFalse(it.toString(), it.isLongClickable)
            assertEquals(it.toString(), null, it.contentDescription)
        }
    }

    @Test
    fun castGlyphScalesWithTheStepText() {
        for (scale in listOf(1f, 1.3f)) {
            val step = texts(screen(scale))[6]
            val text = step.text as Spanned
            val span = text.getSpans(0, text.length, ImageSpan::class.java).single()
            val at = text.getSpanStart(span)
            assertEquals("$nbsp${nbsp}Cast,", text.substring(at, at + 7))
            assertEquals(step.textSize * 0.95f, span.drawable.bounds.width().toFloat(), 1f)
            assertEquals(span.drawable.bounds.width(), span.drawable.bounds.height())
        }
    }

    @Test
    fun staysInsideTheOverscanSafeAreaAtDefaultText() = assertFits(1f)

    @Test
    fun staysInsideTheOverscanSafeAreaAtLargestText() = assertFits(1.3f)

    /** Before Android 14 every size scales linearly, headline included: the tallest case. */
    @Test
    @Config(sdk = [33])
    fun staysInsideTheOverscanSafeAreaAtLargestLinearText() = assertFits(1.3f)

    private fun assertFits(scale: Float) {
        val root = screen(scale)
        val safe = Rect(96, 54, 1824, 1026)
        val boxes = texts(root).map { view ->
            val box = Rect(0, 0, view.width, view.height).also { root.offsetDescendantRectToMyCoords(view, it) }
            assertTrue("${spoken(view)} $box outside $safe", safe.contains(box))
            val layout = view.layout
            assertTrue("${spoken(view)} clipped", layout.height <= view.height)
            for (line in 0 until layout.lineCount) {
                assertEquals(0, layout.getEllipsisCount(line))
                assertTrue("${spoken(view)} too wide", layout.getLineWidth(line) <= view.width)
            }
            spoken(view) to box
        }
        boxes.forEachIndexed { i, (name, box) ->
            boxes.drop(i + 1).forEach { (other, next) -> assertFalse("$name overlaps $other", Rect.intersects(box, next)) }
        }
        // Sender labels, and the glyph with its "Cast", are never split over two lines.
        val views = texts(root)
        for ((index, phrase) in listOf(4 to "your browser", 6 to "  Cast,", 6 to "to show", 8 to "Choose a TV\u2026")) {
            val view = views[index]
            val plain = view.text.toString().replace(nbsp, ' ')
            val start = plain.indexOf(phrase)
            assertTrue(phrase, start >= 0)
            assertEquals(phrase, view.layout.getLineForOffset(start), view.layout.getLineForOffset(start + phrase.length - 1))
        }
    }
}
