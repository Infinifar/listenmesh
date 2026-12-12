package io.github.infinifar.listenmesh.verification

import android.app.Activity
import android.app.Instrumentation
import android.os.Build
import android.os.Bundle
import android.util.Log
import runSdkSmoke

class SdkInstrumentation : Instrumentation() {
    override fun onCreate(arguments: Bundle?) {
        super.onCreate(arguments)
        start()
    }

    override fun onStart() {
        val report = Bundle().apply { putInt("sdk", Build.VERSION.SDK_INT) }
        try {
            val summary = targetContext.assets.open("v0.hex").bufferedReader().useLines(::runSdkSmoke)
            report.putString("summary", summary)
            runPlayerSmoke(this)
            report.putString("player", "streaming, scheduled playback, seek and preload passed")
            finish(Activity.RESULT_OK, report)
        } catch (error: Throwable) {
            report.putString("error", Log.getStackTraceString(error))
            finish(Activity.RESULT_CANCELED, report)
        }
    }
}
