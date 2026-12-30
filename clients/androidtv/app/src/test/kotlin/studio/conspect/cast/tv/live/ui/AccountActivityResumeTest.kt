package studio.conspect.cast.tv.live.ui

import android.content.Intent
import android.os.Looper
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Before
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.Robolectric
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.Shadows.shadowOf
import org.robolectric.annotation.Config
import studio.conspect.cast.tv.live.account.AccessTokens
import studio.conspect.cast.tv.live.account.AccountSession
import studio.conspect.cast.tv.live.account.Sealer
import studio.conspect.cast.tv.live.account.TokenStore
import studio.conspect.cast.tv.live.account.Tokens
import studio.conspect.cast.tv.live.service.LiveConnection
import studio.conspect.cast.tv.live.service.LiveService
import studio.conspect.cast.tv.live.session.EngineHttp
import studio.conspect.cast.tv.live.session.EngineResponse
import java.io.File

/** #1081: the sign-in screen that is already open (singleTask) answers a running broadcast's sign-in request. */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35])
class AccountActivityResumeTest {
    private var signals = 0
    private val instance = AccountSession::class.java.getDeclaredField("instance").apply { isAccessible = true }
    private lateinit var tokens: AccessTokens

    @Before fun setUp() {
        val plain = object : Sealer {
            override fun seal(plain: ByteArray, aad: ByteArray) = plain
            override fun open(sealed: ByteArray, aad: ByteArray) = sealed
        }
        val noCalls = object : EngineHttp {
            override fun call(method: String, url: String, bearer: String?, body: String?, contentType: String): EngineResponse =
                error("no calls: $url")
        }
        val file = File(RuntimeEnvironment.getApplication().noBackupFilesDir, "resume-test-account.bin")
        file.delete()
        instance.set(AccountSession, null)
        tokens = AccountSession.shared { AccessTokens(noCalls, TokenStore(file, plain)) }
        LiveService.activeRig = null
        LiveConnection.onSignedIn = { signals++ }
    }

    @After fun tearDown() {
        instance.set(AccountSession, null)
        LiveConnection.onSignedIn = null
        LiveConnection.account = null
    }

    private fun signIn() = assertTrue(tokens.signedIn(Tokens("acc", Long.MAX_VALUE / 2, "ref", "a")))

    private fun resumeIntent() = Intent(RuntimeEnvironment.getApplication(), AccountActivity::class.java)
        .putExtra(AccountActivity.EXTRA_RESUME, true)

    private fun idleUntil(done: () -> Boolean) {
        val deadline = System.nanoTime() + 5_000_000_000L
        while (!done() && System.nanoTime() < deadline) { shadowOf(Looper.getMainLooper()).idle(); Thread.sleep(10) }
        shadowOf(Looper.getMainLooper()).idle()
        assertTrue("timed out", done())
    }

    /** The first start is still reading the account when the request arrives: one answer, one signal. */
    @Test fun aResumeRequestToTheOpenScreenSignalsOnceAndCloses() {
        signIn()
        val controller = Robolectric.buildActivity(AccountActivity::class.java)
        val activity = controller.get()
        synchronized(tokens) { // holds the account thread so the first result is still outstanding
            controller.setup()
            assertFalse(activity.isFinishing)
            controller.newIntent(resumeIntent())
        }
        idleUntil { activity.isFinishing }
        assertEquals(1, signals)
    }
}
