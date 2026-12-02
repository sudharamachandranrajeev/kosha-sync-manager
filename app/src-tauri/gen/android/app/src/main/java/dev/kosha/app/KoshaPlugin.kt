package dev.kosha.app

import android.app.Activity
import android.content.ActivityNotFoundException
import android.content.Intent
import android.net.Uri
import android.os.Environment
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
}
