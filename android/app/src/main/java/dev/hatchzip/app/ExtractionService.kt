package dev.hatchzip.app

import android.app.Service
import android.content.Intent
import android.os.IBinder

/**
 * The foreground service (type dataSync) that will own a run, hold the wake
 * lock and show the notification with Pause. Declared now so the manifest
 * permission check covers it; nothing starts it yet.
 */
class ExtractionService : Service() {
    override fun onBind(intent: Intent?): IBinder? = null
}
