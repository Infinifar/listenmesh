package io.github.infinifar.listenmesh.example

import io.github.infinifar.listenmesh.Content
import java.io.InputStream
import java.net.HttpURLConnection
import java.net.URI
import java.net.URLEncoder
import org.json.JSONObject

/** Local configuration for one trusted music library and one signed-in user. */
class OpenSubsonicAccount(server: String, library: String, private val apiKey: String) {
    private val provider = "opensubsonic:$library"
    private val base = URI(server.trimEnd('/') + "/")

    init {
        require(base.host != null && base.rawUserInfo == null && base.rawQuery == null && base.rawFragment == null)
        require(base.scheme == "https" || (base.scheme == "http" && base.host == "127.0.0.1"))
        require(library.matches(Regex("[a-zA-Z0-9_.-]{1,64}")) && apiKey.isNotBlank())
    }

    fun reference(songId: String): Content {
        require(songId.isNotBlank())
        return Content(provider, songId, null, null)
    }

    internal fun stream(content: Content, consume: (InputStream, Long) -> Unit) {
        require(content.provider == provider && content.id.isNotBlank() && content.fingerprint == null)
        request("getSong", content.id) { _, input ->
            val metadata = ByteArray(512 * 1024)
            var used = 0
            while (used < metadata.size) {
                val count = input.read(metadata, used, metadata.size - used)
                if (count == -1) break
                used += count
            }
            check(used < metadata.size)
            val response = JSONObject(String(metadata, 0, used, Charsets.UTF_8)).getJSONObject("subsonic-response")
            check(response.getString("status") == "ok" && response.getJSONObject("song").get("id") == content.id)
        }
        request("stream", content.id) { http, input ->
            val type = http.contentType.orEmpty().substringBefore(';').trim().lowercase()
            check(type.startsWith("audio/") || type == "application/octet-stream" || type == "application/ogg")
            consume(input, http.getHeaderField("Content-Length")?.toLongOrNull() ?: -1L)
        }
    }

    private fun request(method: String, id: String, read: (HttpURLConnection, InputStream) -> Unit) {
        val body = ("c=ListenMesh&v=1.16.1&f=json&apiKey=" + URLEncoder.encode(apiKey, "UTF-8") +
            "&id=" + URLEncoder.encode(id, "UTF-8") + if (method == "stream") "&format=raw" else "").toByteArray()
        val http = base.resolve("rest/$method.view").toURL().openConnection() as HttpURLConnection
        try {
            http.instanceFollowRedirects = false
            http.useCaches = false
            http.connectTimeout = 10_000
            http.readTimeout = 15_000
            http.requestMethod = "POST"
            http.doOutput = true
            http.setRequestProperty("Content-Type", "application/x-www-form-urlencoded")
            http.setRequestProperty("Accept-Encoding", "identity")
            http.setFixedLengthStreamingMode(body.size)
            http.outputStream.use { it.write(body) }
            check(http.responseCode == 200)
            http.inputStream.use { read(http, it) }
        } finally {
            http.disconnect()
        }
    }
}
