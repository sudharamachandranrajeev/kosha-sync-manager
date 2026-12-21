package dev.kosha.app

import android.Manifest
import android.app.Activity
import android.content.Intent
import android.content.pm.PackageManager
import android.net.Uri
import android.os.Bundle
import android.provider.MediaStore
import android.provider.OpenableColumns
import android.widget.Toast
import androidx.core.content.IntentCompat
import java.io.File
import java.io.InputStream
import java.text.SimpleDateFormat
import java.util.Date
import java.util.Locale

/**
 * "Share to Kosha". Copies each shared file, byte for byte, into `shared/<date>/` in Kosha's
 * home, then asks the background job to run. That folder syncs in Upload mode as
 * "Shared to Kosha" (src/phone.rs), so nothing is lost if the network is down right now.
 */
class ShareActivity : Activity() {

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        val uris = shared(intent)
        if (uris.isEmpty()) {
            Toast.makeText(this, "Kosha takes files, not text.", Toast.LENGTH_SHORT).show()
            finish()
            return
        }
        // Ask once for photo locations (Android otherwise strips them from what Kosha reads).
        if (checkSelfPermission(Manifest.permission.ACCESS_MEDIA_LOCATION) != PackageManager.PERMISSION_GRANTED) {
            requestPermissions(arrayOf(Manifest.permission.ACCESS_MEDIA_LOCATION), ASK)
        } else {
            copyAll(uris)
        }
    }

    override fun onRequestPermissionsResult(code: Int, permissions: Array<out String>, results: IntArray) {
        super.onRequestPermissionsResult(code, permissions, results)
        if (code == ASK) copyAll(shared(intent))
    }

    private fun copyAll(uris: List<Uri>) {
        Toast.makeText(this, "Saving ${files(uris.size)} for Kosha…", Toast.LENGTH_SHORT).show()
        val app = applicationContext
        Thread {
            val day = SimpleDateFormat("yyyy-MM-dd", Locale.ROOT).format(Date())
            val dir = File(app.dataDir, "shared/$day")
            val work = File(app.dataDir, "share-part")
            dir.mkdirs()
            work.mkdirs()
            var saved = 0
            var failed = 0
            for (uri in uris) {
                try {
                    open(uri)?.use { input -> copy(input, work, freeFile(dir, nameOf(uri))) }
                        ?: throw IllegalStateException("cannot open $uri")
                    saved++
                } catch (e: Exception) {
                    failed++
                }
            }
            SyncWorker.syncSoon(app)
            runOnUiThread {
                val text = if (failed == 0) {
                    "Kosha will send ${files(saved)}."
                } else {
                    "Kosha will send ${files(saved)}; ${files(failed)} could not be read."
                }
                Toast.makeText(app, text, Toast.LENGTH_LONG).show()
                finish()
            }
        }.start()
    }

    /** The original bytes, location included, when Android allows it. */
    private fun open(uri: Uri): InputStream? {
        if (uri.scheme != "content") {
            return null
        }
        if (uri.authority == MediaStore.AUTHORITY &&
            checkSelfPermission(Manifest.permission.ACCESS_MEDIA_LOCATION) == PackageManager.PERMISSION_GRANTED
        ) {
            try {
                return contentResolver.openInputStream(MediaStore.setRequireOriginal(uri))
            } catch (e: Exception) {
                // Not a photo or video row: read it as it is.
            }
        }
        return contentResolver.openInputStream(uri)
    }

    private fun nameOf(uri: Uri): String {
        var name: String? = null
        try {
            contentResolver.query(uri, arrayOf(OpenableColumns.DISPLAY_NAME), null, null, null)?.use {
                if (it.moveToFirst()) name = it.getString(0)
            }
        } catch (e: Exception) {
            // Some apps share without a name.
        }
        val clean = (name ?: uri.lastPathSegment ?: "shared")
            .replace(Regex("[/\\\\:*?\"<>|\\x00-\\x1f]"), "_")
            .trim().trimStart('.')
        return clean.ifEmpty { "shared" }
    }

    companion object {
        private const val ASK = 1

        fun shared(intent: Intent): List<Uri> = when (intent.action) {
            Intent.ACTION_SEND ->
                listOfNotNull(IntentCompat.getParcelableExtra(intent, Intent.EXTRA_STREAM, Uri::class.java))
            Intent.ACTION_SEND_MULTIPLE ->
                IntentCompat.getParcelableArrayListExtra(intent, Intent.EXTRA_STREAM, Uri::class.java) ?: emptyList()
            else -> emptyList()
        }

        fun files(n: Int) = if (n == 1) "1 file" else "$n files"

        /** `name`, or "name (2).ext" and so on: a share never replaces an earlier one. */
        fun freeFile(dir: File, name: String): File {
            val dot = name.lastIndexOf('.').takeIf { it > 0 } ?: name.length
            var f = File(dir, name)
            var n = 2
            while (f.exists()) {
                f = File(dir, "${name.substring(0, dot)} ($n)${name.substring(dot)}")
                n++
            }
            return f
        }

        /**
         * Write in `work`, outside the synced folder, then move it in whole: a sync never sees
         * half a file.
         */
        fun copy(input: InputStream, work: File, to: File) {
            val part = File(work, to.name)
            part.outputStream().use { input.copyTo(it) }
            if (!part.renameTo(to)) throw IllegalStateException("cannot save ${to.name}")
        }
    }
}
