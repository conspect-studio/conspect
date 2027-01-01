package studio.conspect.cast.tv.live.media

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

/** #1081: a chosen mic that never opens must not lose the picture. */
class IsoSilenceFillTest {
    private fun pull(s: IsoSilenceFill) = generateSequence { s.next() }.toList()

    @Test fun silenceStartsAfterTheGraceAndNeverPassesThePicture() {
        val s = IsoSilenceFill()
        assertFalse(s.picture(10_000_000))
        assertNull(s.next())
        assertFalse(s.used)
        assertTrue(s.picture(12_000_000))
        val stamps = pull(s)
        assertEquals(10_000_000L, stamps.first())
        assertEquals(10_021_333L, stamps[1])
        assertTrue(stamps.last() in 11_978_000L..12_000_000L)
        assertTrue(s.used)
    }

    @Test fun aMicThatDeliversInTimeGetsNoSilence() {
        val s = IsoSilenceFill()
        s.picture(0)
        assertTrue(s.mic(5_000))
        s.picture(9_000_000)
        s.finishing()
        assertNull(s.next())
        assertFalse(s.used)
    }

    @Test fun aLateMicEndsSilenceWithoutOverlappingIt() {
        val s = IsoSilenceFill()
        s.picture(0)
        s.picture(2_000_000)
        val last = pull(s).last()
        assertFalse(s.mic(last))
        assertTrue(s.mic(last + 21_334))
        s.picture(9_000_000)
        assertNull(s.next())
        assertTrue(s.used)
    }

    @Test fun aTakeShorterThanTheGraceIsFilledAtTheEndAndEosFollowsTheSilence() {
        val s = IsoSilenceFill()
        s.picture(0)
        s.picture(50_000)
        val fed = mutableListOf<Long>()
        val eos = mutableListOf<Int>()
        val drain = IsoAudioDrain(IsoPcmQueue<Long>(), { us, _ -> fed += us }, { eos += it }, s::next)
        drain.inputAvailable(0)
        assertTrue(fed.isEmpty())
        s.finishing()
        drain.finish()
        for (i in 1..3) drain.inputAvailable(i)
        assertEquals(listOf(0L, 21_333L, 42_666L), fed)
        assertEquals(listOf(3), eos)
    }
}
