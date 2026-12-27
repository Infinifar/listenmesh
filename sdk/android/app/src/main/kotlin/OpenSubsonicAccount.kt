package io.github.infinifar.listenmesh.example

import io.github.infinifar.listenmesh.Content
import java.io.FileNotFoundException
import java.io.IOException
import java.io.InputStream
import java.net.URI
import java.util.concurrent.TimeUnit
import okhttp3.Call
import okhttp3.FormBody
import okhttp3.OkHttpClient
import okhttp3.Request
import okhttp3.Response
import org.json.JSONException
import org.json.JSONObject

/** Local configuration for one trusted music library and one signed-in user. */
class OpenSubsonicAccount(server: String, library: String, private val apiKey: String) {
    private val provider = "opensubsonic:$library"
    private val base = URI(server.trimEnd('/') + "/")

    init {
        require(base.host != null && base.rawUserInfo == null && base.rawQuery == null && base.rawFragment == null)
        require(base.scheme == "https" || (base.scheme == "http" && base.host == "127.0.0.1"))
        require(library.matches(Regex("[a-zA-Z0-9_.-]{1,64}")) && library != "." && library != ".." && apiKey.isNotBlank())
    }

    fun reference(songId: String): Content {
        require(songId.isNotBlank())
        return Content(provider, songId, null, null)
    }

    internal fun accepts(content: Content) =
        content.provider == provider && content.id.isNotBlank() && content.fingerprint == null

    // Each decoder owns its calls. Cancelling a replaced track also cancels a
    // request that is still waiting for metadata or response headers.
    internal inner class Transfer(private val content: Content) {
        @Volatile private var cancelled = false
        @Volatile private var current: Call? = null

        fun cancel() {
            cancelled = true
            current?.cancel()
        }

        private fun request(method: String, range: String? = null): Response {
            val form = FormBody.Builder()
                .add("c", "ListenMesh").add("v", "1.16.1").add("f", "json")
                .add("apiKey", apiKey).add("id", content.id)
            if (method == "stream") form.add("format", "raw")
            val request = Request.Builder().url(base.resolve("rest/$method.view").toURL())
                .header("Accept-Encoding", "identity").post(form.build())
            if (range != null) request.header("Range", range)
            val call = http.newCall(request.build())
            current = call
            if (cancelled) throw IOException("Cancelled music request")
            return call.execute()
        }

        private fun authorize() {
            if (!accepts(content)) throw IOException("Unsupported music reference")
            val allowed = request("getSong").use { response ->
                if (response.code != 200) throw unavailable(response.code)
                val input = response.body!!.byteStream()
                val metadata = ByteArray(512 * 1024)
                var used = 0
                while (used < metadata.size) {
                    val count = input.read(metadata, used, metadata.size - used)
                    if (count == -1) break
                    used += count
                }
                if (used == metadata.size) return@use false
                try {
                    val result = JSONObject(String(metadata, 0, used, Charsets.UTF_8))
                        .getJSONObject("subsonic-response")
                    result.getString("status") == "ok" && result.getJSONObject("song").get("id") == content.id
                } catch (_: JSONException) {
                    // Error bodies can echo request data. Never surface them to a player or log.
                    false
                }
            }
            if (!allowed) throw FileNotFoundException("Track unavailable")
        }

        // Media3's default loader treats a missing or inaccessible track as
        // terminal. Leave server overloads and transport failures retryable.
        private fun unavailable(code: Int): IOException = when (code) {
            200, 206, 401, 403, 404, 410 -> FileNotFoundException("Track unavailable")
            else -> IOException("Music server rejected request")
        }

        fun open(range: String? = null): Response {
            authorize()
            val response = request("stream", range)
            if (range != null && response.code == 416) return response
            val type = response.header("Content-Type").orEmpty().substringBefore(';').trim().lowercase()
            if ((response.code == 200 || (response.code == 206 && range != null)) &&
                (response.header("Content-Encoding") ?: "identity").equals("identity", ignoreCase = true) &&
                (type.startsWith("audio/") || type == "application/octet-stream" || type == "application/ogg")) {
                return response
            }
            response.close()
            throw unavailable(response.code)
        }

        fun stream(consume: (InputStream, Long) -> Unit) {
            open().use { response ->
                val body = response.body!!
                consume(body.byteStream(), body.contentLength())
            }
        }
    }

    private companion object {
        val http = OkHttpClient.Builder().followRedirects(false).followSslRedirects(false)
            .readTimeout(15, TimeUnit.SECONDS).build()
    }
}
