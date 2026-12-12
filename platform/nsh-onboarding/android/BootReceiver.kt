package org.miocube.onboarding

import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent

/** BOOT_COMPLETED is delivered after unlock, when the private node identity is accessible. */
class BootReceiver : BroadcastReceiver() {
    override fun onReceive(context: Context, intent: Intent) {
        if (intent.action != Intent.ACTION_BOOT_COMPLETED) return
        if (autoStart(context) && HostService.hasIdentity(context)) HostService.start(context)
    }

    companion object {
        private const val PREFS = "miocube_prefs"
        private const val AUTO_START = "auto_start_on_boot"

        internal fun autoStart(context: Context): Boolean =
            context.getSharedPreferences(PREFS, Context.MODE_PRIVATE).getBoolean(AUTO_START, true)

        internal fun setAutoStart(context: Context, enabled: Boolean): Boolean =
            context.getSharedPreferences(PREFS, Context.MODE_PRIVATE).edit().putBoolean(AUTO_START, enabled).commit()
    }
}
