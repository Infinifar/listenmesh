package io.github.infinifar.listenmesh.verification

import java.io.Closeable
import java.net.InetAddress
import java.net.ServerSocket
import java.net.Socket
import java.net.SocketException
import java.nio.ByteBuffer
import java.nio.ByteOrder
import java.util.concurrent.CountDownLatch
import java.util.concurrent.Executors
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicInteger
import kotlin.math.sin

/** A synthetic HTTP music server. Hold back the first song's tail until playback advances. */
internal class FixtureServer : Closeable {
    private val socket = ServerSocket(0, 4, InetAddress.getByName("127.0.0.1"))
    private val executor = Executors.newFixedThreadPool(3)
    val url = "http://127.0.0.1:${socket.localPort}/music"
    val streams = AtomicInteger()
    private val thirdRequests = AtomicInteger()
    val requests = AtomicInteger()
    val finishStream = CountDownLatch(1)
    val awaitingHeaders = CountDownLatch(1)
    val cancelledHeaders = CountDownLatch(1)
    val awaitingPromotion = CountDownLatch(1)
    val finishPromotion = CountDownLatch(1)
    val promotionAttempts = AtomicInteger()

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
        check(id in setOf("one", "two", "three", "blocked", "promotion", "short", "short-padded",
            "eof", "eof-padded", "wrong", "denied", "forbidden", "redirect"))
        val stream = line == "POST /music/rest/stream.view HTTP/1.1"
        check(stream || line == "POST /music/rest/getSong.view HTTP/1.1")
        val fields = setOf("apiKey=test-key", "c=ListenMesh", "v=1.16.1", "f=json", "id=$id")
        check(body == if (stream) fields + "format=raw" else fields)
        val out = peer.getOutputStream()
        if (id == "forbidden") {
            out.write("HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".toByteArray())
            return
        }
        if (id == "redirect") {
            out.write(("HTTP/1.1 307 Redirect\r\nLocation: $url/rest/other.view\r\n" +
                "Content-Length: 0\r\nConnection: close\r\n\r\n").toByteArray())
            return
        }
        if (stream && id == "blocked") {
            // No response headers. Only a peer close can complete this
            // check. A socket timeout must not look like cancellation.
            peer.soTimeout = 10_000
            awaitingHeaders.countDown()
            try {
                if (input.read() == -1) cancelledHeaders.countDown()
            } catch (_: SocketException) {
                cancelledHeaders.countDown()
            }
            return
        }
        if (stream && id == "promotion" && promotionAttempts.incrementAndGet() == 1) {
            awaitingPromotion.countDown()
            check(finishPromotion.await(10, TimeUnit.SECONDS))
            out.write("HTTP/1.1 503 Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".toByteArray())
            return
        }
        if (stream && (id == "short" || id == "short-padded")) {
            val range = if (id == "short") "bytes 8-9/10" else "Bytes 008-009/010"
            out.write(("HTTP/1.1 206 Partial Content\r\nContent-Type: audio/wav\r\n" +
                "Content-Range: $range\r\nContent-Length: 2\r\nConnection: close\r\n\r\nWA").toByteArray())
            return
        }
        if (stream && (id == "eof" || id == "eof-padded")) {
            val range = if (id == "eof") "bytes */8" else "Bytes */008"
            out.write(("HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: $range\r\n" +
                "Content-Length: 0\r\nConnection: close\r\n\r\n").toByteArray())
            return
        }
        if (stream && id == "wrong") {
            out.write(("HTTP/1.1 206 Partial Content\r\nContent-Type: audio/wav\r\n" +
                "Content-Range: bytes 0-3/1024\r\nContent-Length: 4\r\nConnection: close\r\n\r\nRIFF").toByteArray())
            return
        }
        if (stream && id == "denied") {
            val body = """{"subsonic-response":{"status":"failed","error":{"code":70}}}"""
            out.write(("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n" +
                "Content-Length: ${body.length}\r\nConnection: close\r\n\r\n$body").toByteArray())
            return
        }
        if (id == "three" && thirdRequests.incrementAndGet() == 1) {
            peer.getOutputStream().write("HTTP/1.1 503 Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".toByteArray())
            return
        }
        val type = if (stream) "audio/wav" else "application/json"
        val bytes = if (stream) {
            streams.incrementAndGet()
            wave(if (id == "one") 440 else 660)
        } else """{"subsonic-response":{"status":"ok","song":{"id":"$id"}}}""".toByteArray()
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
        finishPromotion.countDown()
        socket.close()
        executor.shutdownNow()
    }
}
