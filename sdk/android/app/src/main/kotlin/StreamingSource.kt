package io.github.infinifar.listenmesh.example

import android.media.MediaDataSource
import java.io.File
import java.io.IOException
import java.io.InputStream
import java.io.RandomAccessFile

/** A single forward POST, with random reads from its downloaded prefix. */
internal class StreamingSource(cache: File) : MediaDataSource() {
    private val lock = Object()
    private val file = File.createTempFile("lmp", ".audio", cache).let { path ->
        try { RandomAccessFile(path, "rw") } finally { path.delete() }
    }
    private var closed = false
    private var length = -1L
    @Volatile var available = 0L
        private set
    @Volatile var complete = false
        private set

    fun receive(input: InputStream, advertised: Long, start: () -> Unit) {
        val limit = 128L * 1024 * 1024
        check(advertised in -1..limit)
        val buffer = ByteArray(32 * 1024)
        while (true) {
            val n = input.read(buffer)
            synchronized(lock) {
                if (closed) return
                if (n < 0) {
                    check(available > 0 && (advertised < 0 || advertised == available))
                    length = available
                    complete = true
                    lock.notifyAll()
                    return
                }
                length = advertised
                check(available + n <= if (length < 0) limit else length)
                file.seek(available)
                file.write(buffer, 0, n)
                if (available == 0L) start()
                available += n
                lock.notifyAll()
            }
        }
    }

    override fun getSize(): Long = synchronized(lock) { length }

    override fun readAt(position: Long, buffer: ByteArray, offset: Int, size: Int): Int = synchronized(lock) {
        if (size == 0) return 0
        while (!closed && !complete && position >= available && (length < 0 || position < length)) {
            lock.wait()
        }
        if (closed) throw IOException("Media source closed")
        if (position >= available) return -1
        file.seek(position)
        file.read(buffer, offset, minOf(size.toLong(), available - position).toInt())
    }

    override fun close() = synchronized(lock) {
        closed = true
        lock.notifyAll()
        file.close()
    }
}
