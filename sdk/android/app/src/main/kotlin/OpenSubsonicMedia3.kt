package io.github.infinifar.listenmesh.example

import android.net.Uri
import androidx.media3.common.C
import androidx.media3.common.MediaItem
import androidx.media3.common.ParserException
import androidx.media3.common.PlaybackException
import androidx.media3.datasource.BaseDataSource
import androidx.media3.datasource.DataSource
import androidx.media3.datasource.DataSourceException
import androidx.media3.datasource.DataSpec
import io.github.infinifar.listenmesh.Content
import java.io.Closeable
import java.io.EOFException
import java.io.IOException
import java.io.InputStream
import okhttp3.Response

/**
 * Install this factory on one dedicated ExoPlayer. Only the signed-in account
 * selects the network origin. MediaItem and DataSpec contain no credentials.
 */
class OpenSubsonicMedia3(private val account: OpenSubsonicAccount) : DataSource.Factory, Closeable {
    private val active = mutableSetOf<OpenSubsonicAccount.Transfer>()
    @Volatile private var cancellation = 0L
    @Volatile private var closed = false

    private fun uri(content: Content) = Uri.Builder().scheme("listenmesh-track").authority("catalog")
        .appendPath(content.provider).appendPath(content.id).appendPath("audio").build()

    /** Resolve synchronously. Media3 opens the authenticated stream on its loader thread. */
    fun mediaItem(content: Content): MediaItem? =
        if (!closed && account.accepts(content)) MediaItem.fromUri(uri(content)) else null

    override fun createDataSource(): DataSource = Source()

    /** Cancel this engine's outstanding requests while keeping its factory reusable. */
    fun cancelPending() = cancel(permanent = false)

    /** Cancel pending metadata and audio requests when a membership ends. */
    override fun close() = cancel(permanent = true)

    private fun cancel(permanent: Boolean) {
        val transfers = synchronized(active) {
            if (permanent) closed = true
            cancellation++
            active.toList().also { active.clear() }
        }
        transfers.forEach { it.cancel() }
    }

    private inner class Source : BaseDataSource(true) {
        private var current: Uri? = null
        private var transfer: OpenSubsonicAccount.Transfer? = null
        private var response: Response? = null
        private var bytesLeft = 0L

        override fun getUri(): Uri? = current

        override fun open(dataSpec: DataSpec): Long {
            // Scope cancellation to this open, not the DataSource. A new
            // seek or foreground retry can legitimately reuse the same source.
            val started = cancellation
            check(transfer == null)
            transferInitializing(dataSpec)
            val id = dataSpec.uri.pathSegments.getOrNull(1)
            if (id.isNullOrBlank() || uri(account.reference(id)) != dataSpec.uri) {
                throw IOException("Unsupported music reference")
            }
            val start = dataSpec.position
            val count = dataSpec.length
            if (count > 0 && count - 1 > Long.MAX_VALUE - start) throw IOException("Invalid byte range")
            val range = when {
                count > 0 -> "bytes=$start-${start + (count - 1)}"
                start > 0 -> "bytes=$start-"
                else -> null
            }
            val request = account.Transfer(account.reference(id))
            synchronized(active) {
                if (closed) throw IOException("Music source closed")
                if (cancellation != started) throw IOException("Cancelled music request")
                active.add(request)
                transfer = request
            }
            try {
                val reply = request.open(range)
                response = reply
                bytesLeft = readableBytes(reply, start, count)
                current = dataSpec.uri
                transferStarted(dataSpec)
                // Media3 requires the requested length for a bounded DataSpec
                // even if a valid short last range or exact EOF yields less.
                return if (count > 0) count else bytesLeft
            } catch (error: Exception) {
                close()
                throw error
            }
        }

        override fun read(buffer: ByteArray, offset: Int, length: Int): Int {
            if (length == 0) return 0
            if (bytesLeft == 0L) return C.RESULT_END_OF_INPUT
            val size = if (bytesLeft < 0) length else minOf(length.toLong(), bytesLeft).toInt()
            val reply = checkNotNull(response)
            val n = reply.body!!.byteStream().read(buffer, offset, size)
            if (n == -1) {
                if (bytesLeft > 0 && (reply.code == 206 || reply.body!!.contentLength() >= 0)) {
                    throw EOFException("Truncated music stream")
                }
                bytesLeft = 0
                return C.RESULT_END_OF_INPUT
            }
            if (bytesLeft > 0) bytesLeft -= n.toLong()
            bytesTransferred(n)
            return n
        }

        override fun close() {
            val request = transfer ?: return
            synchronized(active) { active.remove(request) }
            transfer = null
            request.cancel()
            response?.close()
            response = null
            if (current != null) {
                current = null
                transferEnded()
            }
        }
    }
}

private val partialRange = Regex("bytes ([0-9]+)-([0-9]+)/([0-9]+)", RegexOption.IGNORE_CASE)
private val unsatisfiedRange = Regex("bytes \\*/([0-9]+)", RegexOption.IGNORE_CASE)

private fun readableBytes(reply: Response, start: Long, count: Long): Long {
    val body = reply.body!!
    val length = body.contentLength()
    val contentRange = reply.header("Content-Range")
    fun beyondEnd(): Nothing = throw DataSourceException(PlaybackException.ERROR_CODE_IO_READ_POSITION_OUT_OF_RANGE)
    if (reply.code == 416) {
        val total = unsatisfiedRange.matchEntire(contentRange.orEmpty())?.groupValues?.get(1)?.toLongOrNull()
        if (total == start) return 0L
        beyondEnd()
    }
    fun invalid(): Nothing = throw ParserException.createForMalformedDataOfUnknownType(
        "Incorrect music byte range", null
    )
    if (reply.code == 206) {
        val fields = partialRange.matchEntire(contentRange.orEmpty())?.groupValues ?: invalid()
        val first = fields[1].toLongOrNull() ?: invalid()
        val last = fields[2].toLongOrNull() ?: invalid()
        val total = fields[3].toLongOrNull() ?: invalid()
        if (first != start || first > last || last >= total) invalid()
        val expected = if (count > 0) minOf(count, total - start) else total - start
        if (last - first + 1 != expected || (length >= 0 && length != expected)) invalid()
        return expected
    }

    // Some servers ignore Range on form POST. Consume the same authenticated
    // response from zero, without forwarding credentials to a second URL.
    if (contentRange != null) invalid()
    if (length >= 0 && start > length) beyondEnd()
    if (length == start) return 0L
    if (start != 0L) skipPrefix(body.byteStream(), start)
    if (length < 0) return count
    return if (count > 0) minOf(count, length - start) else length - start
}

private fun skipPrefix(input: InputStream, start: Long) {
    var remaining = start
    val buffer = ByteArray(16 * 1024)
    while (remaining > 0) {
        val n = input.read(buffer, 0, minOf(buffer.size.toLong(), remaining).toInt())
        if (n < 0) throw EOFException("Music stream ended before requested position")
        remaining -= n.toLong()
    }
}
