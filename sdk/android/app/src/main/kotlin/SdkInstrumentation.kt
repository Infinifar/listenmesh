package io.github.infinifar.listenmesh.verification

import android.app.Activity
import android.app.Instrumentation
import android.os.Build
import android.os.Bundle
import android.util.Log
import runSdkSmoke

class SdkInstrumentation : Instrumentation() {
    private var pair: String? = null

    override fun onCreate(arguments: Bundle?) {
        super.onCreate(arguments)
        pair = arguments?.getString("pair")
        start()
    }

    override fun onStart() {
        val report = Bundle().apply { putInt("sdk", Build.VERSION.SDK_INT) }
        try {
            if (pair != null) {
                report.putString("pair", runRoomPair(this, solo = pair == "solo"))
                finish(Activity.RESULT_OK, report)
                return
            }
            val summary = targetContext.assets.open("v0.hex").bufferedReader().useLines(::runSdkSmoke)
            report.putString("summary", summary)
            runPlayerSmoke(this)
            runMedia3Smoke(this)
            report.putString("media3", "ExoPlayer playback, seek and completion passed")
            report.putString("player", "streaming, scheduled playback, seek and preload passed")
            finish(Activity.RESULT_OK, report)
        } catch (error: Throwable) {
            report.putString("error", Log.getStackTraceString(error))
            finish(Activity.RESULT_CANCELED, report)
        }
    }
}
