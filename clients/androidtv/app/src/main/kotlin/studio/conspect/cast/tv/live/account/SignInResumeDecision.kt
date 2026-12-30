package studio.conspect.cast.tv.live.account

/** Whether successful account access should resume an already-running broadcast. */
internal fun shouldNotifyLiveResume(resume: Boolean): Boolean = resume
