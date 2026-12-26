package io.github.infinifar.listenmesh.verification

import android.app.Instrumentation
import android.net.Uri
import android.os.SystemClock
import androidx.media3.common.MediaItem
import androidx.media3.common.Player
import androidx.media3.datasource.DataSpec
import androidx.media3.exoplayer.ExoPlayer
import io.github.infinifar.listenmesh.*
import io.github.infinifar.listenmesh.example.Media3RoomPlayer
import io.github.infinifar.listenmesh.example.OpenSubsonicAccount
import io.github.infinifar.listenmesh.example.OpenSubsonicMedia3
import java.io.File
import java.io.IOException
import java.util.concurrent.Executors
import java.util.concurrent.TimeUnit
import java.nio.ByteBuffer
import java.nio.ByteOrder

private fun checkMedia3Streams() {
    FixtureServer().use { server ->
        val music = OpenSubsonicAccount(server.url, "test", "test-key")
        OpenSubsonicMedia3(music).use { streams ->
            fun spec(id: String): DataSpec {
                val item = checkNotNull(streams.mediaItem(music.reference(id)))
                return DataSpec.Builder().setUri(checkNotNull(item.localConfiguration).uri)
                    .setPosition(8).setLength(4).build()
            }
            val source = streams.createDataSource()
            fun rejects(spec: DataSpec) {
                try {
                    check(runCatching { source.open(spec) }.exceptionOrNull() is IOException)
                } finally {
                    source.close()
                }
            }
            rejects(DataSpec.Builder().setUri("https://foreign.example/track").build())
            check(server.requests.get() == 0)
            rejects(spec("redirect"))
            check(server.requests.get() == 1)
            rejects(spec("wrong"))
            rejects(spec("denied"))
            try {
                // This server ignores Range and sends no length. Do not expose the prefix or tail.
                check(source.open(spec("two")) == 4L)
                val bytes = ByteArray(16)
                var used = 0
                while (used < 4) {
                    val count = source.read(bytes, used, bytes.size - used)
                    check(count > 0)
                    used += count
                }
                check(used == 4 && String(bytes, 0, used, Charsets.US_ASCII) == "WAVE")
                check(source.read(bytes, 0, 1) == -1)
            } finally {
                source.close()
            }
            val worker = Executors.newSingleThreadExecutor()
            try {
                val pending = worker.submit { rejects(spec("blocked")) }
                check(server.awaitingHeaders.await(5, TimeUnit.SECONDS))
                streams.close()
                pending.get(3, TimeUnit.SECONDS)
                rejects(spec("two"))
            } finally {
                worker.shutdownNow()
            }
        }
    }
}

internal fun runMedia3Smoke(app: Instrumentation) {
    checkMedia3Streams()
    // Two seconds of silent PCM give the real decoder a seekable local source.
    val file = File.createTempFile("listenmesh-", ".wav", app.targetContext.cacheDir)
    val bytes = 2 * 44_100 * 2
    val wav = ByteBuffer.allocate(44 + bytes).order(ByteOrder.LITTLE_ENDIAN)
    wav.put("RIFF".toByteArray()).putInt(36 + bytes).put("WAVEfmt ".toByteArray())
    wav.putInt(16).putShort(1).putShort(1).putInt(44_100).putInt(88_200).putShort(2).putShort(16)
    wav.put("data".toByteArray()).putInt(bytes)
    file.writeBytes(wav.array())
    val song = Content("local:test", "silence", null, null)
    val first = QueueEntry(1uL, song, null)
    val second = first.copy(entryId = 2uL)
    val suspended = PlaybackTarget(1uL, first, second, PlaybackState.SUSPENDING, 400uL, 0u, 0u, true)
    val playing = suspended.copy(generation = 2uL, state = PlaybackState.PLAYING,
        nominalRate = 1_250_000u, rate = 1_250_000u, seek = false)
    lateinit var player: ExoPlayer
    lateinit var adapter: Media3RoomPlayer
    var resolutions = 0
    var errors = 0
    var restored = false
    fun await(label: String, condition: () -> Boolean) {
        val deadline = SystemClock.elapsedRealtime() + 8_000
        while (SystemClock.elapsedRealtime() < deadline) {
            var done = false
            app.runOnMainSync { done = condition() }
            if (done) return
            SystemClock.sleep(20)
        }
        error("Timeout waiting for Media3 $label")
    }
    try {
        app.runOnMainSync {
            player = ExoPlayer.Builder(app.targetContext).build()
            player.repeatMode = Player.REPEAT_MODE_ONE
            adapter = Media3RoomPlayer(player, { errors++ }) { content ->
                resolutions++
                if (content == song || (restored && content == song.copy(provider = "local:other")))
                    MediaItem.fromUri(Uri.fromFile(file)) else null
            }
            adapter.apply(suspended)
            adapter.apply(suspended.copy(seek = false))
        }
        await("prepare") {
            val sample = adapter.sample()
            sample?.ready == true && sample.generation == 1uL && sample.positionMs in 350uL..450uL &&
                (sample.bufferedUntil ?: 0uL) >= sample.positionMs && !player.playWhenReady &&
                player.mediaItemCount == 1 && player.repeatMode == Player.REPEAT_MODE_OFF && resolutions == 1
        }
        app.runOnMainSync { adapter.apply(playing) }
        await("rate") { player.isPlaying && player.currentPosition > 500 && player.playbackParameters.speed == 1.25f }
        app.runOnMainSync {
            adapter.apply(suspended.copy(generation = 3uL, positionMs = 900uL))
            adapter.apply(suspended.copy(generation = 4uL, positionMs = 1_200uL))
        }
        await("latest seek") {
            val sample = adapter.sample()
            sample?.ready == true && sample.generation == 4uL && !sample.ended &&
                sample.positionMs in 1_150uL..1_250uL && !player.isPlaying
        }
        app.runOnMainSync { adapter.apply(playing.copy(generation = 5uL, positionMs = 1_200uL)) }
        await("end") { adapter.sample()?.let { it.ended && !it.ready && it.generation == 5uL } == true }
        app.runOnMainSync { adapter.apply(suspended.copy(generation = 6uL, current = second, next = null)) }
        await("repeat") {
            val sample = adapter.sample()
            sample?.ready == true && !sample.ended && sample.generation == 6uL &&
                sample.positionMs in 350uL..450uL && resolutions == 2 && errors == 0
        }
        app.runOnMainSync {
            val foreign = first.copy(content = song.copy(provider = "local:other"))
            val rejected = suspended.copy(generation = 7uL, current = foreign)
            adapter.apply(rejected)
            adapter.apply(rejected)
        }
        await("unavailable song") { errors == 1 && resolutions == 3 && adapter.sample() == null }
        val allowed = first.copy(content = song.copy(provider = "local:other"))
        app.runOnMainSync {
            restored = true
            adapter.apply(suspended.copy(generation = 8uL, current = allowed, positionMs = 900uL))
            check(resolutions == 3 && adapter.retry() && !adapter.retry())
        }
        await("explicit retry at latest position") {
            val sample = adapter.sample()
            sample?.ready == true && sample.positionMs in 850uL..950uL &&
                sample.generation == 8uL && resolutions == 4 && errors == 1
        }
        app.runOnMainSync {
            // Re-evaluate the same entry if a fingerprint appears. Never carry
            // audio or readiness from an earlier, less restrictive reference.
            fun rejectFingerprint() {
                val signed = allowed.content.copy(fingerprint = Fingerprint("example", byteArrayOf(1, 2)))
                adapter.apply(suspended.copy(generation = 9uL, current = allowed.copy(content = signed)))
            }
            rejectFingerprint()
            rejectFingerprint()
        }
        await("changed fingerprint") { errors == 2 && resolutions == 5 && adapter.sample() == null }
        app.runOnMainSync {
            adapter.apply(null)
            check(!adapter.retry())
        }
        await("stop") { adapter.sample() == null && player.mediaItemCount == 0 && !player.playWhenReady }
    } finally {
        app.runOnMainSync {
            adapter.close()
            player.release()
        }
        file.delete()
    }
}
