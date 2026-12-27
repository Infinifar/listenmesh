package io.github.infinifar.listenmesh.verification

import android.app.Activity
import android.app.Instrumentation
import android.os.Build
import android.os.Bundle
import android.util.Log
import io.github.infinifar.listenmesh.RoomStatus
import io.github.infinifar.listenmesh.example.OpenSubsonicAccount
import io.github.infinifar.listenmesh.example.RoomConnection
import io.github.infinifar.listenmesh.example.RoomPlayer
import runSdkSmoke

/** Only public SDK APIs are visible to this app. Exercise them after shrinking the APK. */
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
            runMedia3Smoke(this)
            report.putString("media3", "ExoPlayer playback, seek and completion passed")
            runOnMainSync {
                val account = OpenSubsonicAccount("https://music.example", "home", "fixture")
                RoomPlayer(targetContext.cacheDir, account) { error(it) }.use { player ->
                    RoomConnection("wss://room.example", "https://player.example", "demo", player).use {
                        check(it.client.status() == RoomStatus.IDLE)
                        check(it.client.snapshot() == null && player.sample() == null)
                    }
                }
            }
            report.putString("binary", "RoomConnection and RoomPlayer initialized and closed")
            finish(Activity.RESULT_OK, report)
        } catch (error: Throwable) {
            report.putString("error", Log.getStackTraceString(error))
            finish(Activity.RESULT_CANCELED, report)
        }
    }
}
