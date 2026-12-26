package studio.conspect.cast.tv.live.service

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test
import java.io.File

/** Every key the model can produce has a string; only engine-naming keys take a name, and each has a public twin. */
class NotificationStringsTest {
    private val strings: Map<String, String> by lazy {
        val file = generateSequence(File("").absoluteFile) { it.parentFile }
            .flatMap { sequenceOf(File(it, "src/main/res/values/strings.xml"), File(it, "app/src/main/res/values/strings.xml"),
                File(it, "clients/androidtv/app/src/main/res/values/strings.xml")) }
            .first { it.isFile }
        Regex("""<string name="([a-z0-9_]+)">(.*?)</string>""").findAll(file.readText())
            .associate { it.groupValues[1] to it.groupValues[2] }
    }

    private fun keys(): Set<String> {
        val out = HashSet<String>()
        val facts = mutableListOf<OffScreenFacts>()
        for (s in Sending.entries) for (cam in listOf(true, false)) for (mic in listOf(true, false))
            for (muted in listOf(true, false)) for (call in listOf(true, false)) for (iso in listOf(true, false))
                for (gap in listOf(0L, 240L)) for (low in listOf(true, false))
                    facts += OffScreenFacts(s, cam, mic, true, muted, call, iso, gap, low)
        for (f in facts) {
            val (t, x) = NotificationModel.ongoing(f); out += t; out += x
            for (e in OffScreenEvent.entries) NotificationModel.alert(e, f).let { out += it.title; out += it.text }
        }
        return out
    }

    /** Every typed text, reachable or not, names a string that exists (and engine texts a public twin). */
    @Test fun everyTextEntryHasAString() {
        val missing = Text.entries.map { it.key }.filter { it !in strings } +
            Text.entries.filter { it.namesEngine }.map { it.key + "_public" }.filter { it !in strings }
        assertTrue("missing strings: $missing", missing.isEmpty())
    }

    @Test fun everyModelKeyHasAString() {
        val missing = keys().filter { it !in strings }
        assertTrue("missing strings: $missing", missing.isEmpty())
    }

    @Test fun onlyEngineKeysTakeANameAndEachHasANamelessPublicTwin() {
        for (k in keys()) {
            val text = strings.getValue(k)
            if (k in NotificationModel.NAMES_ENGINE) {
                assertTrue(k, text.contains("%1\$s"))
                val public = strings["${k}_public"]
                assertTrue("${k}_public missing", public != null)
                assertFalse("${k}_public names something", public!!.contains("%"))
            } else assertFalse("$k must not format a name", text.contains("%1\$s"))
        }
    }

    @Test fun theNotSendingStatesNeverSaySending() {
        for (k in listOf("live_title_not_sending", "live_text_still_trying", "live_text_not_sending_for"))
            assertFalse(k, strings.getValue(k).lowercase().replace("not sending", "").contains("sending"))
        assertEquals("Conspect keeps broadcasting when you leave the app or lock the phone. Only Stop ends it.",
            strings.getValue("live_keeps_broadcasting"))
    }
}
