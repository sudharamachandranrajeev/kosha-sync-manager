package dev.kosha.app

import android.content.Context

/** Kosha's engine, called straight from the background job: no window or webview needed. */
object KoshaNative {
    init {
        System.loadLibrary("kosha_app")
    }

    /**
     * One sync pass over every folder. `metered` and `charging` are the network and power now,
     * for folders that sync only on Wi-Fi or a charger.
     * During a big transfer it calls `worker.moving(…)` with how far it has got.
     * Returns JSON: {"reached": bool, "needs": [text, …]}.
     */
    external fun syncOnce(context: Context, home: String, metered: Boolean, charging: Boolean, worker: SyncWorker): String

    /** Ask a running pass to stop soon (Android is ending the job). */
    external fun stop()
}
