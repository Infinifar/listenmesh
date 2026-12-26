package io.github.infinifar.listenmesh.example

import android.os.Handler
import android.os.Looper
import io.github.infinifar.listenmesh.*
import java.io.Closeable
import java.net.URI
import java.security.SecureRandom
import javax.net.ssl.SSLHandshakeException
import javax.net.ssl.SSLPeerUnverifiedException
import okhttp3.Authenticator
import okhttp3.CookieJar
import okhttp3.OkHttpClient
import okhttp3.Request
import okhttp3.Response
import okhttp3.WebSocket
import okhttp3.WebSocketListener
import okio.ByteString
import okio.ByteString.Companion.toByteString

/** Create, start, control and close on the player's looper. Never share a client across memberships. */
class RoomConnection(
    endpoint: String,
    private val origin: String,
    room: String,
    player: PlayerAdapter,
    joinToken: ByteArray? = null,
    http: OkHttpClient = OkHttpClient(),
    private val onStatus: (RoomStatus) -> Unit = {},
    private val onError: (String) -> Unit = {},
) : Closeable {
    private val handler = Handler(checkNotNull(Looper.myLooper()))
    private var authority = checkedServer(endpoint)
    private val limit = maxEnvelopeSize().toInt()
    private val sockets = http.newBuilder()
        .followRedirects(false).followSslRedirects(false)
        .cookieJar(CookieJar.NO_COOKIES).authenticator(Authenticator.NONE)
        .apply {
            interceptors().clear()
            networkInterceptors().clear()
        }.build()

    private fun authorityOnly(value: String): URI {
        val uri = runCatching { URI(value) }.getOrNull()
        require(uri != null && uri.host != null && uri.rawUserInfo == null &&
            uri.rawPath.isNullOrEmpty() && uri.rawQuery == null && uri.rawFragment == null &&
            !value.endsWith(':') && (uri.port == -1 || uri.port in 1..65535))
        return uri
    }

    private fun checkedServer(server: String): String = server.removeSuffix("/").also {
        require(it.all { c -> c.code in 33..126 } && '%' !in it && '\\' !in it && authorityOnly(it).scheme == "wss")
    }

    init {
        val page = authorityOnly(origin)
        require(page.scheme == "https" || (page.scheme == "http" &&
            page.host in setOf("localhost", "127.0.0.1", "[::1]")))
    }

    /** Called once per blocked attempt on the playback looper. Only the issue is exposed. */
    var onRouteIssue: ((RoomRouteIssue) -> Unit)? = null
    private var routeReported = false
    private var released = false
    private var previous = RoomStatus.IDLE
    private var socket: WebSocket? = null
    private var current = 0uL

    private val transport = object : RoomTransport {
        override fun connect(connection: ULong, path: String) {
            current = connection
            try {
                val request = Request.Builder().url(authority + path)
                    .header("Origin", origin).header("Sec-WebSocket-Protocol", "lmp.v0").build()
                socket = sockets.newWebSocket(request, Listener(connection))
            } catch (_: Exception) {
                // Never reenter RoomClient from inside a native callback.
                disconnected(connection) { 1002 }
            }
        }

        override fun send(connection: ULong, frame: ByteArray): Boolean =
            current == connection && frame.size <= limit && socket?.send(frame.toByteString()) == true

        override fun close(connection: ULong, leave: Boolean) {
            if (current != connection) return
            val active = detach() ?: return
            if (!leave || !active.close(1000, null)) active.cancel()
        }
    }

    val clientId = clientIdFromBytes(ByteArray(16).also { SecureRandom().nextBytes(it) })
    val client = RoomClient(room, clientId, joinToken, transport, player)

    private fun detach(): WebSocket? {
        current = 0uL
        return socket.also { socket = null }
    }

    private fun drive(action: () -> Unit) {
        try {
            action()
        } catch (_: RoomException) {
            onError("Room protocol operation failed")
        }
        if (released) return
        val status = client.status()
        if (status != previous) {
            previous = status
            if (status == RoomStatus.CLOSED) handler.removeCallbacks(tick)
            onStatus(status)
        }
        if (released) return
        if (status != RoomStatus.RECONNECTING) {
            routeReported = false
        } else if (!routeReported) {
            val notify = onRouteIssue ?: return
            val issue = client.routeIssue() ?: return
            routeReported = true
            notify(issue)
        }
    }

    private val tick = object : Runnable {
        override fun run() {
            drive { client.tick() }
            if (!released && previous != RoomStatus.CLOSED) handler.postDelayed(this, 50)
        }
    }

    fun start() {
        check(Looper.myLooper() == handler.looper && !released && previous == RoomStatus.IDLE)
        client.start()
        handler.post(tick)
        drive {}
    }

    /** Resume with an app-trusted WSS authority, including the same one after recovery. */
    fun retryRoute(server: String) {
        check(Looper.myLooper() == handler.looper && !released)
        val next = checkedServer(server)
        client.retryRoute()
        authority = next
        routeReported = false
    }

    override fun close() {
        check(Looper.myLooper() == handler.looper)
        if (released) return
        released = true
        handler.removeCallbacksAndMessages(null)
        try {
            client.leave()
        } finally {
            detach()?.cancel()
            client.close()
        }
    }

    // Socket callbacks may race a retry or a local leave. Match the original
    // connection on the playback looper before touching the native client.
    private fun post(connection: ULong, action: () -> Unit) {
        handler.post {
            if (!released && current == connection) drive(action)
        }
    }

    private fun disconnected(connection: ULong, closeCode: () -> Int) {
        post(connection) {
            val code = closeCode()
            detach()
            client.disconnected(connection, code.toUShort())
            if (code != 1000 && client.status() == RoomStatus.CLOSED) {
                onError("Room connection closed ($code)")
            }
        }
    }

    private inner class Listener(private val id: ULong) : WebSocketListener() {
        // Prefer an observed route close over a transport failure queued on the same looper.
        @Volatile private var routeCode: Int? = null

        private fun closed(code: Int) {
            if (code == 4014 || code == 4015) routeCode = code
            disconnected(id) { routeCode ?: code }
        }

        private fun reject(webSocket: WebSocket) {
            closed(1002)
            webSocket.cancel()
        }

        override fun onOpen(webSocket: WebSocket, response: Response) {
            if (response.headers("Sec-WebSocket-Protocol") != listOf("lmp.v0")) {
                reject(webSocket)
                return
            }
            post(id) { client.opened(id) }
        }

        override fun onMessage(webSocket: WebSocket, text: String) = reject(webSocket)

        override fun onMessage(webSocket: WebSocket, bytes: ByteString) {
            if (bytes.size > limit) {
                reject(webSocket)
                return
            }
            post(id) { client.receive(id, bytes.toByteArray()) }
        }

        override fun onClosing(webSocket: WebSocket, code: Int, reason: String) {
            closed(code)
            webSocket.close(1000, null)
        }

        override fun onClosed(webSocket: WebSocket, code: Int, reason: String) = closed(code)

        override fun onFailure(webSocket: WebSocket, t: Throwable, response: Response?) {
            val terminal = t is SSLHandshakeException || t is SSLPeerUnverifiedException ||
                (response != null && response.code < 500 && response.code !in setOf(408, 429))
            closed(if (terminal) 1002 else 1006)
        }
    }
}
