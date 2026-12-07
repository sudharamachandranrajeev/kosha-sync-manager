package dev.kosha.app

import android.app.Activity
import android.content.ActivityNotFoundException
import android.content.Intent
import android.net.ConnectivityManager
import android.net.Uri
import android.os.BatteryManager
import android.os.Environment
import android.os.PowerManager
import android.provider.Settings
import android.webkit.MimeTypeMap
import androidx.core.content.FileProvider
import app.tauri.annotation.Command
import app.tauri.annotation.InvokeArg
import app.tauri.annotation.TauriPlugin
import app.tauri.plugin.Invoke
import app.tauri.plugin.JSObject
import app.tauri.plugin.Plugin
import java.io.File

@InvokeArg
class OpenArgs {
    lateinit var path: String
}

@InvokeArg
class ScheduleArgs {
    var unmetered: Boolean = true
    var charging: Boolean = false
}

/**
 * What only Android can do for Kosha. Called from Rust (src/phone.rs), never from the window.
 */
@TauriPlugin
class KoshaPlugin(private val activity: Activity) : Plugin(activity) {

    /** Whether Kosha may read and write ordinary folders, and where the Download folder is. */
    @Command
    fun storage(invoke: Invoke) {
        val r = JSObject()
        r.put("granted", Environment.isExternalStorageManager())
        r.put(
            "downloads",
            Environment.getExternalStoragePublicDirectory(Environment.DIRECTORY_DOWNLOADS).absolutePath,
        )
        invoke.resolve(r)
    }

    /** Open Android's own "All files access" switch for Kosha. */
    @Command
    fun askStorage(invoke: Invoke) {
        val page = Intent(
            Settings.ACTION_MANAGE_APP_ALL_FILES_ACCESS_PERMISSION,
            Uri.parse("package:" + activity.packageName),
        )
        try {
            activity.startActivity(page)
        } catch (e: ActivityNotFoundException) {
            // Some phones only have the list of all apps.
            activity.startActivity(Intent(Settings.ACTION_MANAGE_ALL_FILES_ACCESS_PERMISSION))
        }
        invoke.resolve()
    }

    /** Hand a file to whichever app the user picks to open it. */
    @Command
    fun open(invoke: Invoke) {
        val file = File(invoke.parseArgs(OpenArgs::class.java).path)
        val uri = FileProvider.getUriForFile(activity, activity.packageName + ".fileprovider", file)
        val type = MimeTypeMap.getSingleton().getMimeTypeFromExtension(file.extension.lowercase())
            ?: "application/octet-stream"
        val view = Intent(Intent.ACTION_VIEW)
            .setDataAndType(uri, type)
            .addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
        try {
            activity.startActivity(Intent.createChooser(view, null))
            invoke.resolve()
        } catch (e: ActivityNotFoundException) {
            invoke.reject("No app on this phone can open ${file.name}.")
        }
    }

    /** Start, or change the rules of, the background job. */
    @Command
    fun schedule(invoke: Invoke) {
        val a = invoke.parseArgs(ScheduleArgs::class.java)
        SyncWorker.schedule(activity.applicationContext, a.unmetered, a.charging)
        invoke.resolve()
    }

    /** The network and power now, for folders that sync only on Wi-Fi or a charger. */
    @Command
    fun conditions(invoke: Invoke) {
        val net = activity.getSystemService(ConnectivityManager::class.java)
        val battery = activity.getSystemService(BatteryManager::class.java)
        val r = JSObject()
        r.put("metered", net.isActiveNetworkMetered)
        r.put("charging", battery.isCharging)
        invoke.resolve(r)
    }

    /** Whether Android's battery saving leaves the background job alone, and when it last ran. */
    @Command
    fun background(invoke: Invoke) {
        val power = activity.getSystemService(PowerManager::class.java)
        val r = JSObject()
        r.put("exempt", power.isIgnoringBatteryOptimizations(activity.packageName))
        val last = activity.getSharedPreferences("kosha", android.content.Context.MODE_PRIVATE)
            .getLong("last_pass", 0)
        if (last > 0) r.put("lastPass", last)
        invoke.resolve(r)
    }

    /** Android's own question: let Kosha run in the background without battery limits. */
    @Command
    fun askBackground(invoke: Invoke) {
        val ask = Intent(
            Settings.ACTION_REQUEST_IGNORE_BATTERY_OPTIMIZATIONS,
            Uri.parse("package:" + activity.packageName),
        )
        try {
            activity.startActivity(ask)
        } catch (e: ActivityNotFoundException) {
            activity.startActivity(Intent(Settings.ACTION_IGNORE_BATTERY_OPTIMIZATION_SETTINGS))
        }
        invoke.resolve()
    }
}
