package dev.hatchzip.app

import android.app.Notification
import java.io.File
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import android.os.Build
import android.os.IBinder
import android.os.PowerManager
import android.os.SystemClock
import android.util.Log
import dev.hatchzip.app.engine.RunState
import dev.hatchzip.app.ui.Message
import dev.hatchzip.app.ui.appLocale
import dev.hatchzip.app.ui.formatBytes
import dev.hatchzip.app.ui.formatPercent
import dev.hatchzip.app.ui.text
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import kotlinx.coroutines.flow.combine
import kotlinx.coroutines.launch

/**
 * The foreground service (type dataSync) that keeps the process alive while
 * a run goes, holds a partial wake lock so the screen turning off does not
 * stall it, and shows the run in a notification with Pause.
 *
 * The run itself belongs to [RunController]; the service only mirrors it
 * and stops itself once the run is no longer going. It is never restarted
 * by the system (START_NOT_STICKY): after the process dies, the run is
 * continued from the Start screen, by the person (docs/android.md).
 */
class ExtractionService : Service() {
    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.Main.immediate)
    private var watching: Job? = null
    private var wakeLock: PowerManager.WakeLock? = null
    private var shownPercent = -1
    private var shownState: RunState? = null
    private var shownPausing = false
    private val countdown = Countdown()

    /** The wall clock time the notification counts down to, null for no countdown. */
    private var shownEnd: Long? = null

    private val app get() = application as HatchZipApp
    private val runs get() = app.runs
    private val queue get() = app.queue
    private var shownPosition = 0

    /**
     * A run is going, or a queue is, which may be between two runs, or its
     * loop is still letting go of an archive it was opening when paused.
     */
    private fun busy(): Boolean = app.packs.state.value.running || runs.state.value?.running == true || queue.state.value?.going == true || queue.working.value

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        if (intent?.action == ACTION_PAUSE) {
            Log.i(TAG, "pause from the notification")
            app.pause()
            return START_NOT_STICKY
        }
        // Called for every startForegroundService, so it comes first: the
        // system ends the app if it does not come within a few seconds.
        try {
            startForeground(NOTIFICATION_ID, notification(), ServiceInfo.FOREGROUND_SERVICE_TYPE_DATA_SYNC)
        } catch (e: IllegalStateException) {
            // ForegroundServiceStartNotAllowedException and its kind: the
            // app was not in front by the time the service came up. A run
            // must not go on without the service, so it is paused, to be
            // continued from the Start screen.
            Log.w(TAG, "could not start in the foreground; pausing the run", e)
            app.pause()
            stopSelf()
            return START_NOT_STICKY
        }
        if (!busy()) {
            stop()
            return START_NOT_STICKY
        }
        holdWakeLock()
        // The "paused" notice is out of date once a run goes on. Android 15
        // and later also send BOOT_COMPLETED when the app is opened after a
        // force stop, so the notice can appear with the app already open.
        manager().cancel(BootReceiver.NOTIFICATION_ID)
        if (watching == null) {
            watching = scope.launch {
                combine(runs.state, queue.state, queue.working, app.packs.state) { _, _, _, _ -> busy() }.collect { busy ->
                    if (!busy) {
                        stop()
                        return@collect
                    }
                    refreshNotification()
                }
            }
        }
        return START_NOT_STICKY
    }

    /**
     * Android 15 and later allow dataSync services 6 hours in 24, then call
     * this, and the service has a few seconds to stop. It is treated exactly
     * like Pause: the engine stops at the next batch boundary, after the
     * journal commit, and the run is continued from the Start screen.
     */
    override fun onTimeout(startId: Int, fgsType: Int) {
        Log.i(TAG, "onTimeout fgsType=$fgsType: pausing the run")
        app.pause()
        stop()
    }

    override fun onDestroy() {
        releaseWakeLock()
        scope.cancel()
        super.onDestroy()
    }

    private fun stop() {
        releaseWakeLock()
        watching?.cancel()
        watching = null
        stopForeground(STOP_FOREGROUND_REMOVE)
        stopSelf()
    }

    private fun holdWakeLock() {
        if (wakeLock?.isHeld == true) return
        val pm = getSystemService(PowerManager::class.java)
        wakeLock = pm.newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "hatchzip:run").apply {
            setReferenceCounted(false)
            // Longer than the 6 hours a dataSync service may run, so the
            // timeout only guards against a lock never released.
            acquire(WAKE_LOCK_MILLIS)
        }
    }

    private fun releaseWakeLock() {
        wakeLock?.takeIf { it.isHeld }?.release()
        wakeLock = null
    }

    /**
     * Posts the notification again only when what it says changed; Android
     * throttles frequent updates. The countdown takes every update but only
     * rides along on those posts, so it never adds one of its own.
     */
    private fun refreshNotification() {
        val pack = app.packs.state.value
        if (pack.running) {
            if (shownPercent != pack.packed || shownPausing != pack.pausing) {
                shownPercent = pack.packed
                shownPausing = pack.pausing
                manager().notify(NOTIFICATION_ID, notification())
            }
            return
        }
        val a = runs.state.value ?: return
        val p = a.progress
        val position = queue.state.value?.takeIf { it.going }?.position ?: 0
        val end = countdown.update(SystemClock.elapsedRealtime(), System.currentTimeMillis(), p.bytesDone, p.bytesTotal, a.running && !a.pausing)
        val percent = (p.fraction * 100).toInt()
        // Pausing is posted too, once, to take the clock off while the run winds down to its batch boundary.
        if (percent == shownPercent && p.state == shownState && a.pausing == shownPausing && position == shownPosition) return
        shownPosition = position
        shownPercent = percent
        shownState = p.state
        shownPausing = a.pausing
        shownEnd = Countdown.steady(shownEnd, end)
        manager().notify(NOTIFICATION_ID, notification())
    }

    private fun notification(): Notification {
        ensureChannel(this)
        val a = runs.state.value
        val builder = Notification.Builder(this, CHANNEL)
            .setSmallIcon(R.drawable.ic_stat_hatchzip)
            .setOngoing(true)
            .setOnlyAlertOnce(true)
            .setCategory(Notification.CATEGORY_PROGRESS)
            .setContentIntent(openApp())
        // Without this, Android 12 and later may hold the notification back for 10 seconds.
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
            builder.setForegroundServiceBehavior(Notification.FOREGROUND_SERVICE_IMMEDIATE)
        }
        val pack = app.packs.state.value
        if (pack.running) {
            val count = pack.job?.count ?: 0
            return builder.setContentTitle(File(pack.work).name)
                .setContentText(resources.getQuantityString(R.plurals.progress_files, count, pack.packed, count))
                .setProgress(count, pack.packed, count == 0 || pack.job?.restoring != null)
                .addAction(pauseAction()).build()
        }
        // A queue's position, "3 of 12", on every archive of it.
        val q = queue.state.value?.takeIf { it.going }
        q?.let { builder.setSubText(getString(R.string.queue_position, it.position, it.total)) }
        // Between two archives of a queue the next is opened and planned.
        if (a == null || (q != null && !a.running)) {
            return builder.setContentTitle(q?.current?.displayName ?: getString(R.string.app_name))
                .setProgress(0, 0, true)
                .addAction(pauseAction())
                .build()
        }
        val p = a.progress
        shownEnd?.let { builder.setWhen(it).setShowWhen(true).setUsesChronometer(true).setChronometerCountDown(true) }
        return builder
            .setContentTitle(a.run.displayName)
            .setContentText(resources.appLocale().let { l -> getString(R.string.progress_bytes, formatPercent(p.fraction, l), formatBytes(p.bytesDone, l), formatBytes(p.bytesTotal, l)) })
            .setProgress(1000, (p.fraction * 1000).toInt(), p.bytesTotal <= 0)
            .addAction(pauseAction())
            .build()
    }

    private fun pauseAction(): Notification.Action = Notification.Action.Builder(
        null,
        getString(R.string.action_pause),
        PendingIntent.getService(
            this,
            0,
            Intent(this, ExtractionService::class.java).setAction(ACTION_PAUSE),
            PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT,
        ),
    ).build()

    private fun openApp(): PendingIntent = openApp(this)

    private fun manager() = getSystemService(NotificationManager::class.java)

    companion object {
        const val TAG = "HatchZipService"
        private const val ACTION_PAUSE = "dev.hatchzip.app.PAUSE"
        /**
         * At IMPORTANCE_DEFAULT, made silent by the channel, not LOW: OxygenOS
         * files LOW channels in a silent section at the bottom of the shade,
         * collapsed, which hid Pause. A channel's importance can't be raised
         * once it exists, so this is a new id and the old one is deleted.
         */
        internal const val CHANNEL = "progress"
        private const val OLD_CHANNEL = "run"
        internal const val NOTIFICATION_ID = 1
        private const val END_NOTIFICATION_ID = 2
        private const val WAKE_LOCK_MILLIS = 7L * 60 * 60 * 1000

        /**
         * Starts the service for the run [RunController] has just adopted.
         * False when Android refused because the app is no longer in front
         * (ForegroundServiceStartNotAllowedException from Android 12).
         */
        fun start(context: Context): Boolean = try {
            context.startForegroundService(Intent(context, ExtractionService::class.java))
            true
        } catch (e: IllegalStateException) {
            Log.w(TAG, "could not start the service", e)
            false
        }

        /**
         * Once a run has stopped and settled, a notification that says how,
         * which the person can dismiss. Posted for every end, a Pause from
         * onTimeout included, when the service is already gone.
         */
        fun showEnd(context: Context, a: ActiveRun) {
            val text = endMessage(a)?.text(context.resources) ?: return
            ensureChannel(context)
            val n = Notification.Builder(context, CHANNEL)
                .setSmallIcon(R.drawable.ic_stat_hatchzip)
                .setContentTitle(a.run.displayName)
                .setContentText(text)
                // The end message can be two sentences, and the engine's
                // English under it.
                .setStyle(Notification.BigTextStyle().bigText(text))
                .setAutoCancel(true)
                .setContentIntent(openApp(context))
                .build()
            context.getSystemService(NotificationManager::class.java).notify(END_NOTIFICATION_ID, n)
        }

        internal fun showPackEnd(context: Context, state: PackState) {
            val job = state.job ?: return
            ensureChannel(context)
            val title = job.restoring ?: if (state.done) job.archive else state.work
            val label = when {
                state.done -> R.string.progress_finished
                state.problem != null -> R.string.progress_stopped
                else -> R.string.notification_paused
            }
            val notification = Notification.Builder(context, CHANNEL)
                .setSmallIcon(R.drawable.ic_stat_hatchzip)
                .setContentTitle(File(title).name)
                .setContentText(context.getString(label))
                .setAutoCancel(true)
                .setContentIntent(openApp(context))
                .build()
            context.getSystemService(NotificationManager::class.java).notify(END_NOTIFICATION_ID, notification)
        }

        /** Once the last archive of a queue has ended: how many were extracted, and whether any was skipped. */
        fun showQueueEnd(context: Context, q: Queue) {
            ensureChannel(context)
            val res = context.resources
            val text = if (q.skipped > 0) {
                res.getQuantityString(R.plurals.queue_end_skipped, q.skipped, q.skipped)
            } else {
                res.getQuantityString(R.plurals.queue_end_extracted, q.extracted, q.extracted)
            }
            val n = Notification.Builder(context, CHANNEL)
                .setSmallIcon(R.drawable.ic_stat_hatchzip)
                .setContentTitle(context.getString(R.string.queue_finished_title))
                .setContentText(text)
                .setStyle(Notification.BigTextStyle().bigText(text))
                .setAutoCancel(true)
                .setContentIntent(openApp(context))
                .build()
            context.getSystemService(NotificationManager::class.java).notify(END_NOTIFICATION_ID, n)
        }

        private fun openApp(context: Context): PendingIntent = PendingIntent.getActivity(
            context,
            0,
            Intent(context, MainActivity::class.java).addFlags(Intent.FLAG_ACTIVITY_SINGLE_TOP),
            PendingIntent.FLAG_IMMUTABLE,
        )

        internal fun ensureChannel(context: Context) {
            val manager = context.getSystemService(NotificationManager::class.java)
            // Called on every progress post: the lookup is cheap, a delete
            // is a write to the system's channel store.
            if (manager.getNotificationChannel(OLD_CHANNEL) != null) manager.deleteNotificationChannel(OLD_CHANNEL)
            // Also for an existing channel: it renames it after a language change.
            manager.createNotificationChannel(
                NotificationChannel(CHANNEL, context.getString(R.string.notification_channel), NotificationManager.IMPORTANCE_DEFAULT).apply {
                    // Shown in the shade with its actions, but never a sound,
                    // a buzz or a heads-up: DEFAULT doesn't peek, only HIGH does.
                    setSound(null, null)
                    enableVibration(false)
                    setShowBadge(false)
                },
            )
        }
    }
}

/**
 * What the end notification says for [a]: for a finished run, the end
 * message RunController said, if any (an emptied archive left behind, a
 * part not deleted), since the person may have left the Progress screen
 * that shows it. Null while the run is still going.
 */
internal fun endMessage(a: ActiveRun): Message? = when (a.progress.state) {
    RunState.Finished -> a.message ?: Message.Text(R.string.progress_finished)
    RunState.Paused -> Message.Text(R.string.notification_paused)
    RunState.Failed -> a.progress.error?.let { Message.Failed(it) } ?: Message.Text(R.string.progress_stopped)
    RunState.Running -> null
}
