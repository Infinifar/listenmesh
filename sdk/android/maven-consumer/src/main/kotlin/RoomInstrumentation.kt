package org.example.roomconsumer

import android.app.Activity
import android.app.Instrumentation
import android.os.Bundle
import android.os.SystemClock
import android.util.Log
import androidx.media3.common.MediaItem
import androidx.media3.exoplayer.ExoPlayer
import io.github.infinifar.listenmesh.*
import io.github.infinifar.listenmesh.example.Media3RoomPlayer
import io.github.infinifar.listenmesh.example.RoomConnection
import java.io.FilterInputStream
import java.io.InputStream
import java.net.InetAddress
import java.net.InetSocketAddress
import java.net.Socket
import java.security.KeyStore
import java.security.cert.CertificateFactory
import javax.net.SocketFactory
import javax.net.ssl.SSLContext
import javax.net.ssl.TrustManagerFactory
import javax.net.ssl.X509TrustManager
import kotlin.math.abs
import okhttp3.OkHttpClient

// Only the test WSS connection uses these sockets. Simulate a silent network
// outage while keeping writes possible until the SDK closes the stale socket.
private class RoomSocket : Socket() {
    @Volatile var silenceIncoming = false

    override fun getInputStream(): InputStream = object : FilterInputStream(super.getInputStream()) {
        override fun read(): Int = receive { super.read() }

        override fun read(bytes: ByteArray, offset: Int, length: Int): Int {
            if (length == 0) return 0
            return receive { super.read(bytes, offset, length) }
        }

        private fun receive(read: () -> Int): Int {
            while (true) {
                val result = read()
                if (result < 0 || !silenceIncoming) return result
            }
        }
    }
}

private class RoomSockets : SocketFactory() {
    @Volatile var latest: RoomSocket? = null
    override fun createSocket() = RoomSocket().also { latest = it }
    override fun createSocket(host: String, port: Int) = open(InetSocketAddress(host, port))
    override fun createSocket(host: InetAddress, port: Int) = open(InetSocketAddress(host, port))
    override fun createSocket(host: String, port: Int, local: InetAddress, localPort: Int) =
        open(InetSocketAddress(host, port), InetSocketAddress(local, localPort))
    override fun createSocket(host: InetAddress, port: Int, local: InetAddress, localPort: Int) =
        open(InetSocketAddress(host, port), InetSocketAddress(local, localPort))

    private fun open(remote: InetSocketAddress, local: InetSocketAddress? = null): Socket {
        val socket = createSocket()
        try {
            if (local != null) socket.bind(local)
            socket.connect(remote)
            return socket
        } catch (error: Exception) {
            socket.close()
            throw error
        }
    }
}

class RoomInstrumentation : Instrumentation() {
    private var step = -1

    override fun onCreate(arguments: Bundle?) {
        super.onCreate(arguments)
        step = checkNotNull(arguments?.getString("step")).toInt()
        start()
    }

    override fun onStart() {
        val report = Bundle()
        try {
            report.putString("room", exercise())
            finish(Activity.RESULT_OK, report)
        } catch (error: Throwable) {
            report.putString("error", Log.getStackTraceString(error))
            finish(Activity.RESULT_CANCELED, report)
        }
    }

    private fun pinnedClient(sockets: RoomSockets): OkHttpClient {
        val cert = targetContext.assets.open("room.pem").use {
            CertificateFactory.getInstance("X.509").generateCertificate(it)
        }
        val store = KeyStore.getInstance(KeyStore.getDefaultType())
        store.load(null)
        store.setCertificateEntry("fixture", cert)
        val factory = TrustManagerFactory.getInstance(TrustManagerFactory.getDefaultAlgorithm())
        factory.init(store)
        val trust = factory.trustManagers.single() as X509TrustManager
        val tls = SSLContext.getInstance("TLS")
        tls.init(null, arrayOf(trust), null)
        return OkHttpClient.Builder().socketFactory(sockets).sslSocketFactory(tls.socketFactory, trust).build()
    }

    private fun onMain(block: () -> Unit) {
        var result: Result<Unit>? = null
        runOnMainSync { result = runCatching(block) }
        checkNotNull(result).getOrThrow()
    }

    private fun exercise(): String {
        val app = targetContext
        val version = app.packageManager.getPackageInfo(app.packageName, 0).versionName
        val saved = app.getSharedPreferences("exercise", 0)
        check(saved.getInt("step", 0) == step) { "Application data did not survive replacement" }
        val previous = saved.getLong("paused", 0)
        val sockets = RoomSockets()
        val http = pinnedClient(sockets)
        val track = Content("local", "song-42", null, null)
        val statuses = mutableListOf<RoomStatus>()
        var failure: String? = null
        val report: (String) -> Unit = { failure = it }
        lateinit var engine: ExoPlayer
        lateinit var player: Media3RoomPlayer
        lateinit var room: RoomConnection
        onMain {
            engine = ExoPlayer.Builder(app).build()
            player = Media3RoomPlayer(engine, report) {
                if (it == track) MediaItem.fromUri("asset:///song-42.wav") else null
            }
            room = RoomConnection("wss://127.0.0.1:19443", "https://player.example", "demo",
                player, ByteArray(32) { 7 }, http, onStatus = { statuses.add(it) }, onError = report)
            room.start()
        }
        try {
            val deadline = SystemClock.elapsedRealtime() + 35_000
            var stage = "join"
            var cutAt = 0L
            var resumedAt = 0L
            var pausedAt = 0L
            var cut: RoomSocket? = null
            while (SystemClock.elapsedRealtime() < deadline) {
                onMain {
                    val client = room.client
                    check(failure == null) { "Failure during $stage (${client.status()}, $statuses): $failure" }
                    if (client.status() != RoomStatus.JOINED) return@onMain
                    val state = client.snapshot() ?: return@onMain
                    check(state.host == room.clientId && state.members.size == 1)
                    val ms = engine.currentPosition
                    val ready = player.sample()?.ready == true
                    when (stage) {
                        "join" -> {
                            if (step == 0) {
                                check(state.queue.isEmpty())
                                client.suggest(track)
                            } else {
                                check(state.queue.single().content == track)
                                check(state.timeline.basePosMs.toLong() == previous)
                            }
                            stage = "prepare"
                        }
                        "prepare" -> if (ready && state.members.single().ready && client.canControl()) {
                            check(abs(ms - previous) <= 250)
                            client.play()
                            stage = "play"
                        }
                        "play" -> if (ready && engine.isPlaying && ms >= previous + 800) {
                            cutAt = ms
                            cut = checkNotNull(sockets.latest).also { it.silenceIncoming = true }
                            stage = "reconnect"
                        }
                        "reconnect" -> if (RoomStatus.RECONNECTING in statuses &&
                            statuses.count { it == RoomStatus.JOINED } == 2 && sockets.latest !== cut &&
                            ready && engine.isPlaying && ms >= cutAt + 500 && client.canControl()) {
                            check(checkNotNull(cut).isClosed) { "Old room socket survived reconnect" }
                            check(state.queue.single().content == track)
                            resumedAt = ms
                            client.pause()
                            stage = "pause"
                        }
                        "pause" -> if (ready && !engine.isPlaying && state.timeline.rate == 0u &&
                            abs(ms - state.timeline.basePosMs.toLong()) <= 250) {
                            pausedAt = state.timeline.basePosMs.toLong()
                        }
                    }
                }
                if (pausedAt > 0) {
                    check(saved.edit().putInt("step", step + 1).putLong("paused", pausedAt).commit())
                    return "$version $step $previous $cutAt $resumedAt $pausedAt"
                }
                SystemClock.sleep(25)
            }
            error("Room timed out at $stage ($statuses)")
        } finally {
            onMain {
                room.close()
                player.close()
                engine.release()
            }
            // Let the explicit WebSocket leave reach the server before the
            // instrumentation process exits and the next APK takes over.
            http.dispatcher.executorService.shutdown()
            check(http.dispatcher.executorService.awaitTermination(5, java.util.concurrent.TimeUnit.SECONDS))
        }
    }
}
