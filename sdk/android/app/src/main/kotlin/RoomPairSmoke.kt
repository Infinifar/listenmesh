package io.github.infinifar.listenmesh.verification

import android.app.Instrumentation
import android.net.Uri
import android.os.Build
import android.os.SystemClock
import androidx.media3.common.MediaItem
import androidx.media3.exoplayer.ExoPlayer
import io.github.infinifar.listenmesh.*
import io.github.infinifar.listenmesh.example.*
import java.io.Closeable
import java.io.File
import java.security.KeyStore
import java.security.cert.CertificateFactory
import javax.net.ssl.SSLContext
import javax.net.ssl.TrustManagerFactory
import javax.net.ssl.X509TrustManager
import okhttp3.OkHttpClient
import kotlin.math.abs

// The host generates a fresh certificate for the listener forwarded over ADB.
// Trust just that certificate, retaining normal hostname verification.
private fun fixtureHttp(app: Instrumentation): OkHttpClient {
    val certificate = app.targetContext.assets.open("room.pem").use {
        CertificateFactory.getInstance("X.509").generateCertificate(it)
    }
    val store = KeyStore.getInstance(KeyStore.getDefaultType())
    store.load(null)
    store.setCertificateEntry("fixture", certificate)
    val factory = TrustManagerFactory.getInstance(TrustManagerFactory.getDefaultAlgorithm())
    factory.init(store)
    val trust = factory.trustManagers.single() as X509TrustManager
    val tls = SSLContext.getInstance("TLS")
    tls.init(null, arrayOf(trust), null)
    return OkHttpClient.Builder().sslSocketFactory(tls.socketFactory, trust).build()
}

private class ObservedPlayer(val player: PlayerAdapter) : PlayerAdapter {
    var target: PlaybackTarget? = null
    var sought = false
    override fun sample() = player.sample()
    override fun apply(target: PlaybackTarget?) {
        this.target = target
        if (target?.state == PlaybackState.SUSPENDING && target.positionMs == 9_000uL) sought = true
        player.apply(target)
    }
}

// Run on two different emulators against one live reference server. Both
// players resolve the same synthetic song independently on their own device.
internal fun runRoomPair(app: Instrumentation, holdStreamTail: Boolean = false): String {
    val http = fixtureHttp(app)
    val media3 = Build.VERSION.SDK_INT >= 35
    val dir = app.targetContext.cacheDir
    val file = File(dir, "room-pair.wav")
    FixtureServer().use { server ->
        if (!holdStreamTail) server.finishStream.countDown()
        if (media3) file.writeBytes(server.wave(440))
        val account = OpenSubsonicAccount(server.url, "test", "test-key")
        val track = account.reference("one")
        val next = account.reference("two")
        val invitation = roomInviteLink("pair/β", "fixture", "test")
        val name = roomFromInvite(invitation, "fixture", "test")
        var failure: String? = null
        val reportError: (String) -> Unit = { failure = it }
        var exo: ExoPlayer? = null
        lateinit var observed: ObservedPlayer
        lateinit var connection: RoomConnection
        app.runOnMainSync {
            val player = if (media3) {
                val engine = ExoPlayer.Builder(app.targetContext).build()
                exo = engine
                Media3RoomPlayer(engine, reportError) {
                    if (it == track) MediaItem.fromUri(Uri.fromFile(file)) else null
                }
            } else RoomPlayer(dir, account, reportError)
            observed = ObservedPlayer(player)
            connection = RoomConnection("wss://127.0.0.1:19443", "https://player.example", name,
                observed, ByteArray(32) { 7 }, http, onError = reportError)
            connection.start()
        }
        try {
            val deadline = SystemClock.elapsedRealtime() + 40_000
            var stage = "join"
            var position: Long? = null
            var role = ""
            while (SystemClock.elapsedRealtime() < deadline) {
                app.runOnMainSync {
                    val client = connection.client
                    val state = client.snapshot() ?: return@runOnMainSync
                    val host = state.host == connection.clientId
                    val target = observed.target
                    val sample = observed.sample()
                    val ms = sample?.positionMs?.toLong() ?: -1
                    val playing = sample?.ready == true && target?.state == PlaybackState.PLAYING &&
                        sample.generation == target.generation
                    // Use real guest suggestions as barriers. A fast host must not seek or
                    // pause before the other decoder has crossed the same playback threshold.
                    fun guestConfirmed(index: Int): Boolean {
                        val entry = state.queue.getOrNull(index) ?: return false
                        return entry.content == next && entry.addedBy != null && entry.addedBy != state.host
                    }
                    when (stage) {
                        "join" -> if (state.members.size == 2) {
                            role = if (host) "host" else "guest"
                            if (host) client.suggest(track)
                            stage = "prepare"
                        }
                        "prepare" -> if (state.queue.firstOrNull()?.content == track &&
                            state.members.all { it.ready } && (!host || client.canControl())) {
                            if (host) client.play()
                            stage = "play"
                        }
                        "play" -> if (playing && ms in 1200..8000) {
                            if (!media3 && holdStreamTail) {
                                // Confirm real OpenSubsonic playback before the server sends EOF.
                                check(server.streams.get() > 0 && sample?.bufferedUntil == null)
                                server.finishStream.countDown()
                            }
                            if (host) {
                                // Keep the local observation even if the guest confirms after 8 s.
                                stage = "wait for guest"
                            } else {
                                client.suggest(next)
                                stage = "seek"
                            }
                        }
                        "wait for guest" -> if (playing && guestConfirmed(1)) {
                            client.seek(9_000uL)
                            stage = "seek"
                        }
                        "seek" -> if (observed.sought && playing && ms >= 10_000 && (!host || guestConfirmed(2))) {
                            if (host) client.pause() else client.suggest(next)
                            stage = "pause"
                        }
                        "pause" -> if (target?.state == PlaybackState.PAUSED && sample?.ready == true &&
                            sample.generation == target.generation && ms >= 10_000 &&
                            abs(ms - target.positionMs.toLong()) <= 250) position = ms
                    }
                }
                check(failure == null) { "Pair failed at $stage: $failure" }
                position?.let { return "$role $it" }
                SystemClock.sleep(25)
            }
            error("Room pair timed out at $stage ($role)")
        } finally {
            app.runOnMainSync {
                connection.close()
                (observed.player as Closeable).close()
                exo?.release()
            }
            file.delete()
        }
    }
}
