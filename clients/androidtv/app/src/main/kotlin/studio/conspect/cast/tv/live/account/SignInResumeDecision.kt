package studio.conspect.cast.tv.live.account

/**
 * Whether successful account access should resume an already-running broadcast. [owner]: the account the running rig
 * was built for (null: no running rig, or lab wiring); [signedIn]: the account signed in now. Another account never
 * resumes it. [resume] preserves the explicit resume path for lab rigs with no account owner.
 */
internal fun shouldNotifyLiveResume(resume: Boolean, owner: String? = null, signedIn: String? = null): Boolean =
    if (owner == null) resume else owner == signedIn
