package dev.hatchzip.app

import android.Manifest
import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.os.Build
import android.util.Log

/**
 * After the phone restarts, says once that a run is paused, if one
 * is. It never continues the run: Android 15 does not let BOOT_COMPLETED
 * start a dataSync service, and a run that goes on unseen is not wanted for
 * a tool that destroys its input. Tapping opens HatchZip on the Start
 * screen, where the run is listed with Continue and Restore.
 */
class BootReceiver : BroadcastReceiver() {
    override fun onReceive(context: Context, intent: Intent) {
        if (intent.action != Intent.ACTION_BOOT_COMPLETED) return
        if (!packFile(context).isFile && !hasPausedRun(context) && !QueueStore.unfinishedIn(queueFile(context))) return
        if (!mayNotify(context)) {
            Log.i(TAG, "a run is paused, but notifications are not allowed")
            return
        }
        notify(context)
        Log.i(TAG, "a run is paused; notified")
    }

    companion object {
        const val TAG = "HatchZipBoot"
        const val CHANNEL = "paused"
        const val NOTIFICATION_ID = 3

        private fun mayNotify(context: Context): Boolean {
            if (Build.VERSION.SDK_INT >= 33 &&
                context.checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) != PackageManager.PERMISSION_GRANTED
            ) {
                return false
            }
            return context.getSystemService(NotificationManager::class.java).areNotificationsEnabled()
        }

        private fun notify(context: Context) {
            val manager = context.getSystemService(NotificationManager::class.java)
            // Created or renamed every time, so the name follows the language.
            manager.createNotificationChannel(
                NotificationChannel(CHANNEL, context.getString(R.string.channel_paused), NotificationManager.IMPORTANCE_LOW),
            )
            val open = PendingIntent.getActivity(
                context,
                0,
                Intent(context, MainActivity::class.java)
                    .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_CLEAR_TASK),
                PendingIntent.FLAG_IMMUTABLE,
            )
            val n = Notification.Builder(context, CHANNEL)
                .setSmallIcon(R.drawable.ic_stat_hatchzip)
                .setContentTitle(context.getString(if (packFile(context).isFile) R.string.notification_paused else R.string.boot_paused))
                .setAutoCancel(true)
                .setContentIntent(open)
                .build()
            manager.notify(NOTIFICATION_ID, n)
        }
    }
}
