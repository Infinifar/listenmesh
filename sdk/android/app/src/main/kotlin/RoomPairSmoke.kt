package io.github.infinifar.listenmesh.verification

import android.app.Instrumentation
import android.os.Build
import android.os.SystemClock
import androidx.media3.datasource.DataSpec
import androidx.media3.exoplayer.ExoPlayer
import androidx.media3.exoplayer.source.DefaultMediaSourceFactory
import io.github.infinifar.listenmesh.*
import io.github.infinifar.listenmesh.example.*
import java.io.Closeable
import java.io.IOException
import java.net.InetAddress
import java.net.Socket
import java.security.KeyStore
import javax.net.SocketFactory
import java.security.cert.CertificateFactory
import javax.net.ssl.SSLContext
import javax.net.ssl.TrustManagerFactory
import javax.net.ssl.X509TrustManager
import okhttp3.FormBody
import okhttp3.OkHttpClient
import okhttp3.Request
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
    return OkHttpClient.Builder().sslSocketFactory(tls.socketFactory, trust).followRedirects(false).build()
}

// Only the room client uses these sockets. Simulate link loss below TLS,
// without touching the independent music stream or sending a room Leave.
private class RoomSockets : SocketFactory() {
    @Volatile private var current: Socket? = null
    private fun track(socket: Socket): Socket = socket.also { current = it }
    override fun createSocket() = track(Socket())
    override fun createSocket(host: String, port: Int) = track(Socket(host, port))
    override fun createSocket(ip: InetAddress, port: Int) = track(Socket(ip, port))
    override fun createSocket(host: String, port: Int, local: InetAddress, src: Int) =
        track(Socket(host, port, local, src))
    override fun createSocket(ip: InetAddress, port: Int, local: InetAddress, src: Int) =
        track(Socket(ip, port, local, src))
    fun drop() = checkNotNull(current).close()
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

private const val MUSIC = "http://127.0.0.1:19444/music"

private fun checkAccess(factory: OpenSubsonicMedia3, account: OpenSubsonicAccount, id: String, allowed: Boolean) {
    val content = account.reference(id)
    check(factory.mediaItem(content.copy(provider = "opensubsonic:elsewhere")) == null)
    val uri = checkNotNull(factory.mediaItem(content)?.localConfiguration).uri
    check(uri.query == null && uri.scheme == "listenmesh-track")
    val source = factory.createDataSource()
    try {
        val spec = DataSpec.Builder().setUri(uri).setPosition(8).setLength(4).build()
        val result = runCatching { source.open(spec) }
        if (!allowed) {
            check(result.exceptionOrNull() is IOException) { "Unauthorized track opened" }
            return
        }
        check(result.getOrThrow() == 4L)
        val buffer = ByteArray(4)
        var offset = 0
        while (offset < buffer.size) {
            val count = source.read(buffer, offset, buffer.size - offset)
            check(count > 0)
            offset += count
        }
        check(buffer.contentEquals("WAVE".toByteArray()) && source.read(buffer, 0, 1) == -1)
    } finally {
        source.close()
    }
}

// Both emulators reach the same host fixture via adb reverse. The fixture
// holds back the stream tail until each decoder reports actual playback.
internal fun runRoomPair(app: Instrumentation, solo: Boolean): String {
    val http = fixtureHttp(app)
    val media3 = Build.VERSION.SDK_INT >= 35
    val dir = app.targetContext.cacheDir
    val key = if (media3) "test-exo" else "test-media"
    val account = OpenSubsonicAccount(MUSIC, "test", key)
    OpenSubsonicMedia3(account).use { streams ->
        if (media3) {
            checkAccess(streams, account, "private", true)
            val other = OpenSubsonicAccount(MUSIC, "test", "test-media")
            OpenSubsonicMedia3(other).use { checkAccess(it, other, "private", false) }
            checkAccess(streams, account, "forbidden", false)
        }
        val track = account.reference("one")
        val next = account.reference("two")
        val invitation = roomInviteLink("pair/β", "fixture", "test")
        val name = roomFromInvite(invitation, "fixture", "test")
        var failure: String? = null
        val reportError: (String) -> Unit = { failure = it }
        val sockets = RoomSockets()
        var reconnecting = false
        var rejoined = false
        var reroutes = 0
        var droppedAt = 0L
        var recoveredMs = 0L
        var exo: ExoPlayer? = null
        lateinit var observed: ObservedPlayer
        lateinit var connection: RoomConnection
        app.runOnMainSync {
            val player = if (media3) {
                val engine = ExoPlayer.Builder(app.targetContext)
                    .setMediaSourceFactory(DefaultMediaSourceFactory(streams)).build()
                exo = engine
                Media3RoomPlayer(engine, streams, reportError)
            } else RoomPlayer(dir, account, reportError)
            observed = ObservedPlayer(player)
            connection = RoomConnection("wss://127.0.0.1:19445", "https://player.example", name,
                observed, ByteArray(32) { 7 }, http.newBuilder().socketFactory(sockets).build(),
                onStatus = { status ->
                    if (droppedAt > 0 && status == RoomStatus.RECONNECTING) reconnecting = true
                    if (reconnecting && status == RoomStatus.JOINED) rejoined = true
                }, onError = reportError)
            connection.onRouteIssue = { issue ->
                // The trusted test endpoints are app configuration. A peer's
                // close reason never supplies the next connection address.
                val expected = when (reroutes) {
                    0 -> RoomRouteIssue.WRONG_NODE
                    1 -> RoomRouteIssue.ROOM_UNAVAILABLE
                    else -> null
                }
                if (issue != expected || connection.client.routeIssue() != issue) {
                    reportError("Unexpected route rejection")
                } else {
                    val invalid = runCatching { connection.retryRoute("wss://127.0.0.1/path") }.exceptionOrNull()
                    if (invalid !is IllegalArgumentException || connection.client.routeIssue() != issue) {
                        reportError("Invalid route consumed the membership retry")
                    } else {
                        val port = if (reroutes++ == 0) 19446 else 19443
                        connection.retryRoute("wss://127.0.0.1:$port")
                    }
                }
            }
            connection.start()
        }
        try {
            val deadline = SystemClock.elapsedRealtime() + 40_000
            var stage = "join"
            var pausedAt = -1L
            var firstNext = 0uL
            var repeated = 0uL
            var role = ""
            while (SystemClock.elapsedRealtime() < deadline) {
                var notifyPlayback = false
                var dropLink = false
                app.runOnMainSync {
                    check(failure == null) { "Pair failed at $stage: $failure" }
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
                        "join" -> if (state.members.size == 2 || (solo && host)) {
                            check(reroutes == 2 && client.routeIssue() == null)
                            role = if (host) "host" else "guest"
                            if (host) client.suggest(track)
                            stage = "prepare"
                        }
                        "prepare" -> if (state.queue.firstOrNull()?.content == track &&
                            state.members.all { it.ready } && (!host || client.canControl())) {
                            if (host) client.play()
                            stage = "play"
                        }
                        "play" -> if (playing && ms >= 1200) {
                            if (!media3) check(sample?.bufferedUntil == null)
                            notifyPlayback = true
                            if (host) {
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
                            abs(ms - target.positionMs.toLong()) <= 250) {
                            pausedAt = ms
                            // Remember both entry IDs. The same song twice must be played twice.
                            firstNext = state.queue[1].entryId
                            repeated = state.queue[2].entryId
                            check(firstNext != repeated && guestConfirmed(1) && guestConfirmed(2))
                            if (host) {
                                stage = "confirm pause"
                            } else {
                                droppedAt = SystemClock.elapsedRealtime()
                                dropLink = true
                                stage = "recover after link loss"
                            }
                        }
                        "recover after link loss" -> if (rejoined && client.status() == RoomStatus.JOINED &&
                            target?.state == PlaybackState.PAUSED && sample?.ready == true &&
                            sample.generation == target.generation && abs(ms - pausedAt) <= 250) {
                            check(!host && state.members.size == 2 && state.members.any { it.clientId == connection.clientId })
                            check(state.queue.size == 3 && state.queue[0].content == track &&
                                state.queue[1].entryId == firstNext && state.queue[2].entryId == repeated)
                            recoveredMs = SystemClock.elapsedRealtime() - droppedAt
                            client.suggest(next)
                            stage = "natural end"
                        }
                        "confirm pause" -> if (guestConfirmed(3)) {
                            client.seek(46_000uL)
                            stage = "resume at tail"
                        }
                        // Seeking while paused preserves the paused state. Wait for the
                        // decoder and the room to agree on the new position before play.
                        "resume at tail" -> if (target?.state == PlaybackState.PAUSED &&
                            target.positionMs == 46_000uL && sample?.ready == true &&
                            sample.generation == target.generation && client.canControl()) {
                            client.play()
                            stage = "natural end"
                        }
                        "natural end" -> if (playing && target.current.content == next && ms > 100) {
                            check(target.current.entryId == firstNext) { "Skipped first repeat" }
                            stage = "repeat"
                        }
                        "repeat" -> if (playing && target.current.entryId != firstNext && ms > 100) {
                            check(target.current.entryId == repeated && target.current.content == next)
                            stage = "done"
                        }
                    }
                }
                check(failure == null) { "Pair failed at $stage: $failure" }
                if (dropLink) sockets.drop()
                if (notifyPlayback) {
                    val request = Request.Builder().url("$MUSIC/playing")
                        .post(FormBody.Builder().add("apiKey", key).build()).build()
                    http.newCall(request).execute().use { check(it.code == 204) }
                }
                if (stage == "done") return "$role $pausedAt $recoveredMs"
                SystemClock.sleep(25)
            }
            error("Room pair timed out at $stage ($role)")
        } finally {
            streams.close()
            app.runOnMainSync {
                connection.close()
                (observed.player as Closeable).close()
                exo?.release()
            }
        }
    }
}
