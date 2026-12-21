package dev.kosha.app

import android.Manifest
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.content.pm.ServiceInfo
import android.net.ConnectivityManager
import android.os.BatteryManager
import android.util.Log
import androidx.core.app.NotificationCompat
import androidx.core.app.NotificationManagerCompat
import androidx.core.content.ContextCompat
import androidx.work.Constraints
import androidx.work.ForegroundInfo
import androidx.work.ExistingPeriodicWorkPolicy
import androidx.work.ExistingWorkPolicy
import androidx.work.NetworkType
import androidx.work.OneTimeWorkRequest
import androidx.work.PeriodicWorkRequest
import androidx.work.WorkManager
import androidx.work.Worker
import androidx.work.WorkerParameters
import org.json.JSONObject
import java.util.concurrent.TimeUnit

/**
 * The background job: every 15 minutes (Android's shortest period), while its network and
 * charging rules hold, one sync pass. It runs with the app closed and swiped away, and
 * WorkManager keeps it scheduled across reboots.
 */
class SyncWorker(context: Context, params: WorkerParameters) : Worker(context, params) {

    override fun doWork(): Result {
        val app = applicationContext
        val net = app.getSystemService(ConnectivityManager::class.java)
        val battery = app.getSystemService(BatteryManager::class.java)
        val out = JSONObject(
            KoshaNative.syncOnce(app, app.dataDir.absolutePath, net.isActiveNetworkMetered, battery.isCharging, this),
        )
        // A foreground job's notification goes when the job ends; a plain one is taken down here.
        if (foreground != true) NotificationManagerCompat.from(app).cancel(MOVING_ID)
        val list = out.optJSONArray("needs")
        val needs = (0 until (list?.length() ?: 0)).map { list!!.getString(it) }
        Log.i("Kosha", "background pass: reached=${out.optBoolean("reached")} needs=${needs.size} error=${out.optString("error")} moving_error=${out.optString("moving_error")}")
        notifyNeeds(app, needs)
        app.getSharedPreferences(PREFS, Context.MODE_PRIVATE).edit()
            .putLong("last_pass", System.currentTimeMillis() / 1000)
            .apply()
        return if (out.optBoolean("reached", true)) Result.success() else Result.retry()
    }

    override fun onStopped() {
        KoshaNative.stop()
    }

    /** null until a big transfer starts; then whether the job became a foreground job. */
    private var foreground: Boolean? = null

    /**
     * Called from Rust during a big transfer (10 files or more), at most once a second:
     * "Shared: sending 3 of 40" with a progress bar, while it lasts. The job asks to run in the
     * foreground so Android lets it finish; where Android refuses (a job started in the
     * background on Android 12+), the notification still shows and the next pass carries on.
     */
    @Suppress("unused")
    fun moving(root: String, text: String, no: Long, of: Long) {
        val app = applicationContext
        if (foreground == null) Log.i("Kosha", "big transfer: $root $text")
        if (ContextCompat.checkSelfPermission(app, Manifest.permission.POST_NOTIFICATIONS)
            != PackageManager.PERMISSION_GRANTED
        ) return
        app.getSystemService(NotificationManager::class.java).createNotificationChannel(
            NotificationChannel(MOVING_CHANNEL, "Big transfers", NotificationManager.IMPORTANCE_LOW)
        )
        val note = NotificationCompat.Builder(app, MOVING_CHANNEL)
            .setSmallIcon(R.drawable.ic_launcher_foreground)
            .setContentTitle("Kosha is syncing")
            .setContentText("$root: $text")
            .setProgress(of.toInt(), no.toInt(), false)
            .setOngoing(true)
            .setOnlyAlertOnce(true)
            .setSilent(true)
            .build()
        if (foreground == null) {
            foreground = try {
                setForegroundAsync(ForegroundInfo(MOVING_ID, note, ServiceInfo.FOREGROUND_SERVICE_TYPE_DATA_SYNC)).get()
                true
            } catch (e: Exception) {
                Log.i("Kosha", "big transfer stays a background job: $e")
                false
            }
            if (foreground == true) return
        }
        NotificationManagerCompat.from(app).notify(MOVING_ID, note)
    }

    companion object {
        const val NAME = "kosha-sync"
        private const val PREFS = "kosha"
        private const val CHANNEL = "needs"
        private const val MOVING_CHANNEL = "moving"
        private const val MOVING_ID = 2

        /** (Re)schedule the job with the user's rules. Running jobs are not interrupted. */
        fun schedule(context: Context, unmetered: Boolean, charging: Boolean) {
            context.getSharedPreferences(PREFS, Context.MODE_PRIVATE).edit()
                .putBoolean("unmetered", unmetered)
                .apply()
            val rules = Constraints.Builder()
                .setRequiredNetworkType(if (unmetered) NetworkType.UNMETERED else NetworkType.CONNECTED)
                .setRequiresCharging(charging)
                .build()
            val job = PeriodicWorkRequest.Builder(SyncWorker::class.java, 15, TimeUnit.MINUTES)
                .setConstraints(rules)
                .build()
            WorkManager.getInstance(context)
                .enqueueUniquePeriodicWork(NAME, ExistingPeriodicWorkPolicy.UPDATE, job)
        }

        /**
         * One pass as soon as the network allows (after a share), besides the 15-minute job.
         * Shares wait for Wi-Fi when the user asked for that; they never wait for a charger.
         */
        fun syncSoon(context: Context) {
            val unmetered = context.getSharedPreferences(PREFS, Context.MODE_PRIVATE)
                .getBoolean("unmetered", true)
            val rules = Constraints.Builder()
                .setRequiredNetworkType(if (unmetered) NetworkType.UNMETERED else NetworkType.CONNECTED)
                .build()
            val job = OneTimeWorkRequest.Builder(SyncWorker::class.java).setConstraints(rules).build()
            WorkManager.getInstance(context)
                .enqueueUniqueWork("kosha-soon", ExistingWorkPolicy.APPEND_OR_REPLACE, job)
        }

        /**
         * "Kosha needs you", only for something new: the same list is not repeated every
         * 15 minutes, and a need that went away and came back is told again.
         */
        fun notifyNeeds(context: Context, needs: List<String>) {
            val prefs = context.getSharedPreferences(PREFS, Context.MODE_PRIVATE)
            val before = prefs.getStringSet("notified", emptySet()) ?: emptySet()
            prefs.edit().putStringSet("notified", needs.toSet()).apply()
            val fresh = needs.filter { it !in before }
            if (fresh.isEmpty()) return
            if (ContextCompat.checkSelfPermission(context, Manifest.permission.POST_NOTIFICATIONS)
                != PackageManager.PERMISSION_GRANTED
            ) return
            val manager = context.getSystemService(NotificationManager::class.java)
            manager.createNotificationChannel(
                NotificationChannel(CHANNEL, "Kosha needs you", NotificationManager.IMPORTANCE_DEFAULT)
            )
            val open = PendingIntent.getActivity(
                context, 0,
                Intent(context, MainActivity::class.java).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK),
                PendingIntent.FLAG_IMMUTABLE,
            )
            val text = if (needs.size == 1) needs[0] else "${needs.size} things need you."
            val note = NotificationCompat.Builder(context, CHANNEL)
                .setSmallIcon(R.drawable.ic_launcher_foreground)
                .setContentTitle("Kosha needs you")
                .setContentText(text)
                .setStyle(NotificationCompat.BigTextStyle().bigText(needs.joinToString("\n")))
                .setContentIntent(open)
                .setAutoCancel(true)
                .build()
            NotificationManagerCompat.from(context).notify(1, note)
        }
    }
}
