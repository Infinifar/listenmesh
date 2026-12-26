package io.github.infinifar.listenmesh.verification

import android.app.Instrumentation
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.os.SystemClock
import io.github.infinifar.listenmesh.*
import io.github.infinifar.listenmesh.example.OpenSubsonicAccount
import io.github.infinifar.listenmesh.example.RoomPlayer
import io.github.infinifar.listenmesh.example.StreamingSource
import java.io.Closeable
import java.io.IOException
import java.net.InetAddress
import java.net.ServerSocket
import java.net.Socket
import java.nio.ByteBuffer
import java.nio.ByteOrder
import java.util.concurrent.CountDownLatch
import java.util.concurrent.Executors
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicInteger
import kotlin.math.sin

internal fun runPlayerSmoke(app: Instrumentation) {
    checkStreamingSource(app)
    FixtureServer().use { server ->
        LocalClock().use { local ->
            RoomClockEstimator().use { clock ->
                val t = local.nowNs()
                clock.addProbeReply(ProbeReply(1u, t, t + 1_000uL, t + 1_000uL), t + 2_000uL, ProbeTransport.DATAGRAM)
                val account = OpenSubsonicAccount(server.url, "test", "test-key")
                val first = QueueEntry(1uL, account.reference("one"), null)
                val second = QueueEntry(2uL, account.reference("two"), null)
                val queue = listOf(first, second)
                var report: ClientEnvelope? = null
                var error: String? = null
                val ended = mutableListOf<ULong>()
                lateinit var player: RoomPlayer
                app.runOnMainSync {
                    player = RoomPlayer(app.targetContext.cacheDir, account, local, clock,
                        { report = decodeClientEnvelope(encodeClientEnvelope(it)) }, { error = it }, { ended.add(it) })
                }
                fun update(rev: ULong, state: PlaybackState, ms: ULong = 0uL, entries: List<QueueEntry> = queue,
                           at: ULong = local.nowNs(), speed: UInt = 1_000_000u) {
                    val rate = if (state == PlaybackState.PLAYING) speed else 0u
                    val snapshot = Snapshot("room", Profile.CONTROL_ONLY, HostMode.SINGLE_HOST, null, state,
                        Timeline(at, ms, rate, rev), entries, rev, emptyList())
                    app.runOnMainSync { player.update(1uL, rev, snapshot) }
                }
                fun ready(rev: ULong) = report?.revision == rev &&
                    (report?.body as? ClientMessage.SetReady)?.v1?.ready == true
                fun await(label: String, expectError: Boolean = false, condition: () -> Boolean) {
                    val deadline = SystemClock.elapsedRealtime() + 8_000
                    while (SystemClock.elapsedRealtime() < deadline) {
                        var done = false
                        app.runOnMainSync { done = condition() }
                        if (done) return
                        check(expectError || error == null) { "$label failed: $error" }
                        SystemClock.sleep(20)
                    }
                    error("Timeout waiting for $label")
                }
                try {
                    update(2uL, PlaybackState.PAUSED)
                    await("both decoders") { ready(2uL) && player.nextPrepared }
                    lateinit var delayedCompletion: () -> Unit
                    app.runOnMainSync {
                        delayedCompletion = checkNotNull(player.completionCallback)
                        delayedCompletion() // Paused.
                    }
                    check(ended.isEmpty())
                    val start = local.nowNs() + 500_000_000uL
                    // Simulate a late wake-up while the stream tail is still unavailable.
                    // Seeking before starting for this small offset can stall the decoder.
                    update(3uL, PlaybackState.PLAYING, ms = 120uL, at = start)
                    SystemClock.sleep(100)
                    await("future start") { !player.isPlaying && local.nowNs() < start }
                    await("playing before EOF") {
                        player.isPlaying && (player.positionMs ?: 0) > 120 && !player.fullyDownloaded
                    }
                    server.finishStream.countDown()
                    update(4uL, PlaybackState.SUSPENDING, 2_000uL)
                    app.runOnMainSync { delayedCompletion() }
                    await("group seek") { ready(4uL) && !player.isPlaying && player.positionMs in 1_950..2_050 }
                    check(ended.isEmpty())
                    update(5uL, PlaybackState.PLAYING, ms = 500uL, entries = listOf(second), speed = 1_250_000u)
                    app.runOnMainSync { delayedCompletion() } // Previous queue entry.
                    await("next track") {
                        ready(5uL) && player.isPlaying && player.positionMs in 550..1_500 &&
                            player.playbackSpeed in 1.24f..1.26f
                    }
                    await("decoder completion") { ended == listOf(2uL) }
                    check(server.streams.get() == 2)

                    val third = QueueEntry(3uL, account.reference("three"), null)
                    update(6uL, PlaybackState.PAUSED, entries = listOf(second, third))
                    await("transient preload error", expectError = true) { error == "Cannot preload the next track" }
                    app.runOnMainSync { error = null }
                    update(7uL, PlaybackState.PAUSED, entries = listOf(second, third))
                    await("unchanged head") { ready(7uL) }
                    check(server.requests.get() == 5)
                    update(8uL, PlaybackState.PLAYING, entries = listOf(third))
                    await("retry on promotion") { ready(8uL) && player.isPlaying && (player.positionMs ?: 0) > 100 }
                    check(server.streams.get() == 3)

                    update(9uL, PlaybackState.SUSPENDING, 2_000uL, listOf(third))
                    await("suspended at EOF") { !player.isPlaying && report?.revision == 9uL }
                    app.runOnMainSync { player.completionCallback?.invoke() }
                    check(ended == listOf(2uL))
                    update(10uL, PlaybackState.PLAYING, 2_000uL, listOf(third))
                    await("resume at EOF") { ended == listOf(2uL, 3uL) }
                    update(11uL, PlaybackState.PLAYING, 2_100uL, listOf(third))
                    await("already ended") { report?.revision == 11uL }
                    check(ended == listOf(2uL, 3uL))
                    update(12uL, PlaybackState.PLAYING, 2_500uL, listOf(third.copy(entryId = 4uL)))
                    await("late join past EOF") { ended == listOf(2uL, 3uL, 4uL) }

                    val foreign = first.copy(content = first.content.copy(provider = "opensubsonic:other"))
                    update(13uL, PlaybackState.PAUSED, entries = listOf(foreign))
                    await("foreign library rejected", expectError = true) {
                        error != null && !player.isPlaying && report?.revision == 13uL
                    }
                    check(server.requests.get() == 9 && !ready(13uL))
                } finally {
                    app.runOnMainSync { player.close() }
                }

                // The SDK owns the clock and correction loop in adapter mode.
                val streamsBefore = server.streams.get()
                val track = PlaybackTarget(1uL, second, QueueEntry(3uL, account.reference("three"), null),
                    PlaybackState.SUSPENDING, 500uL, 0u, 0u, true)
                app.runOnMainSync {
                    error = null
                    player = RoomPlayer(app.targetContext.cacheDir, account) { error = it }
                }
                try {
                    app.runOnMainSync {
                        player.apply(track)
                        player.apply(track.copy(seek = false)) // Prepare is still pending.
                    }
                    await("adapter seek and preload") {
                        val sample = player.sample()
                        sample?.ready == true && sample.generation == 1uL && sample.positionMs in 450uL..550uL &&
                            !player.isPlaying && player.nextPrepared
                    }
                    val play = track.copy(generation = 2uL, state = PlaybackState.PLAYING,
                        nominalRate = 1_250_000u, rate = 1_250_000u, seek = false)
                    app.runOnMainSync { player.apply(play) }
                    await("adapter play") { player.isPlaying && player.playbackSpeed in 1.24f..1.26f }
                    if (Build.VERSION.SDK_INT == Build.VERSION_CODES.M) {
                        app.runOnMainSync { player.apply(play.copy(rate = 1_245_000u)) }
                        app.waitForIdleSync()
                        app.runOnMainSync { check(player.playbackSpeed in 1.249f..1.251f) }
                    }
                    app.runOnMainSync {
                        val stale = checkNotNull(player.completionCallback)
                        player.apply(track.copy(generation = 3uL, positionMs = 900uL))
                        stale()
                        check(player.sample()?.ready == false)
                    }
                    await("adapter suspension") {
                        val sample = player.sample()
                        sample?.generation == 3uL && sample.ready && !sample.ended && !player.isPlaying &&
                            sample.positionMs in 850uL..950uL
                    }
                    // Queue the pause immediately after the corrective seek's render,
                    // before the decoder has had a chance to deliver seek completion.
                    app.runOnMainSync { player.apply(play.copy(generation = 4uL, positionMs = 900uL)) }
                    await("adapter resume") { player.isPlaying }
                    app.runOnMainSync {
                        player.apply(play.copy(generation = 5uL, positionMs = 300uL, seek = true))
                        Handler(Looper.getMainLooper()).post {
                            player.apply(track.copy(generation = 6uL, state = PlaybackState.PAUSED, positionMs = 700uL))
                        }
                    }
                    await("pause during corrective seek") {
                        val sample = player.sample()
                        sample?.generation == 6uL && sample.ready && !sample.ended && !player.isPlaying &&
                            sample.positionMs in 650uL..750uL
                    }
                    app.runOnMainSync {
                        player.apply(play.copy(generation = 7uL, current = checkNotNull(play.next),
                            next = null, seek = true, positionMs = 1_000uL))
                    }
                    await("adapter completion") {
                        player.sample()?.let { it.generation == 7uL && it.ended && !it.ready } == true
                    }
                    check(server.streams.get() == streamsBefore + 2)
                    app.runOnMainSync { player.apply(null) }
                    await("adapter stop") { player.sample() == null && player.positionMs == null }
                } finally {
                    app.runOnMainSync { player.close() }
                }
            }
        }
    }
}

private fun checkStreamingSource(app: Instrumentation) {
    val cache = app.targetContext.cacheDir
    StreamingSource(cache).use { source ->
        val bytes = byteArrayOf(1, 2, 3)
        source.receive(bytes.inputStream(), -1) { check(source.size == -1L) }
        val result = ByteArray(3)
        check(source.size == 3L && source.readAt(1, result, 0, 3) == 2)
        check(result.contentEquals(byteArrayOf(2, 3, 0)) && source.readAt(3, result, 0, 3) == -1)
    }
    val executor = Executors.newSingleThreadExecutor()
    try {
        StreamingSource(cache).use { source ->
            val entered = CountDownLatch(1)
            val stopped = executor.submit<Boolean> {
                entered.countDown()
                try {
                    source.readAt(0, ByteArray(1), 0, 1)
                    false
                } catch (_: IOException) {
                    true
                }
            }
            check(entered.await(2, TimeUnit.SECONDS))
            source.close()
            check(stopped.get(2, TimeUnit.SECONDS))
        }
    } finally {
        executor.shutdownNow()
    }
}

/** A synthetic HTTP music server. Hold back the first song's tail until playback advances. */
internal class FixtureServer : Closeable {
    private val socket = ServerSocket(0, 4, InetAddress.getByName("127.0.0.1"))
    private val executor = Executors.newFixedThreadPool(3)
    val url = "http://127.0.0.1:${socket.localPort}/music"
    val streams = AtomicInteger()
    private val thirdRequests = AtomicInteger()
    val requests = AtomicInteger()
    val finishStream = CountDownLatch(1)

    init {
        executor.submit {
            while (!socket.isClosed) {
                val peer = socket.accept()
                executor.submit { peer.use { serve(it) } }
            }
        }
    }

    private fun serve(peer: Socket) {
        requests.incrementAndGet()
        peer.soTimeout = 5_000
        val input = peer.getInputStream().bufferedReader(Charsets.US_ASCII)
        val line = input.readLine()
        val headers = generateSequence { input.readLine() }.takeWhile { it.isNotEmpty() }.toList()
        val length = headers.first { it.startsWith("Content-Length:", true) }.substringAfter(':').trim().toInt()
        check(length in 1..512)
        val body = CharArray(length) { input.read().toChar() }.concatToString().split('&').toSet()
        val id = body.single { it.startsWith("id=") }.substringAfter('=')
        check(id in setOf("one", "two", "three"))
        val stream = line == "POST /music/rest/stream.view HTTP/1.1"
        check(stream || line == "POST /music/rest/getSong.view HTTP/1.1")
        val fields = setOf("apiKey=test-key", "c=ListenMesh", "v=1.16.1", "f=json", "id=$id")
        check(body == if (stream) fields + "format=raw" else fields)
        if (id == "three" && thirdRequests.incrementAndGet() == 1) {
            peer.getOutputStream().write("HTTP/1.1 503 Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".toByteArray())
            return
        }
        val type = if (stream) "audio/wav" else "application/json"
        val bytes = if (stream) {
            streams.incrementAndGet()
            wave(if (id == "one") 440 else 660)
        } else """{"subsonic-response":{"status":"ok","song":{"id":"$id"}}}""".toByteArray()
        val out = peer.getOutputStream()
        val size = if (stream && id == "two") "" else "Content-Length: ${bytes.size}\r\n"
        out.write(("HTTP/1.1 200 OK\r\nContent-Type: $type\r\n${size}Connection: close\r\n\r\n").toByteArray())
        if (stream && id == "one") {
            val tail = 512 * 1024
            out.write(bytes, 0, bytes.size - tail)
            check(finishStream.await(12, TimeUnit.SECONDS))
            out.write(bytes, bytes.size - tail, tail)
        } else out.write(bytes)
    }

    fun wave(hz: Int): ByteArray {
        val rate = 44_100
        val samples = rate * if (hz == 440) 48 else 2
        val out = ByteBuffer.allocate(44 + 2 * samples).order(ByteOrder.LITTLE_ENDIAN)
        out.put("RIFF".toByteArray()).putInt(36 + samples * 2).put("WAVEfmt ".toByteArray())
        out.putInt(16).putShort(1).putShort(1).putInt(rate).putInt(2 * rate).putShort(2).putShort(16)
        out.put("data".toByteArray()).putInt(samples * 2)
        repeat(samples) { out.putShort((100 * sin(it * 2.0 * Math.PI * hz / rate)).toInt().toShort()) }
        return out.array()
    }

    override fun close() {
        finishStream.countDown()
        socket.close()
        executor.shutdownNow()
    }
}
