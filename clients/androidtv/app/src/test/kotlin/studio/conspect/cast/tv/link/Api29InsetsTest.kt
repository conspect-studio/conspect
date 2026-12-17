package studio.conspect.cast.tv.link

import android.app.Application
import android.graphics.Insets
import android.view.WindowInsets
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [29], application = Application::class)
class Api29InsetsTest {
    @Test fun gestureInsetsArePaddingOnApi29() {
        val s = ShellScreen(RuntimeEnvironment.getApplication(), FormFactor.PHONE, false, {}) {}
        s.render(LinkFixtures.linked(), false)
        val ins = WindowInsets.Builder()
            .setSystemWindowInsets(Insets.of(0, 80, 0, 20))
            .setSystemGestureInsets(Insets.of(48, 0, 48, 90))
            .build()
        s.applyInsets(ins)
        assertTrue(s.safe.bottom >= 90); assertTrue(s.safe.left >= 48); assertTrue(s.safe.top >= 80)
        assertTrue(s.root.paddingTop >= 80)
    }
}
