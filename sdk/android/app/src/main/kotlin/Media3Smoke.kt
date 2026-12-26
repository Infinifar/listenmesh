package io.github.infinifar.listenmesh.verification

import android.app.Instrumentation
import android.net.Uri
import android.os.SystemClock
import androidx.media3.common.MediaItem
import androidx.media3.common.Player
import androidx.media3.exoplayer.ExoPlayer
import io.github.infinifar.listenmesh.*
import io.github.infinifar.listenmesh.example.Media3RoomPlayer
import java.io.File
import java.nio.ByteBuffer
import java.nio.ByteOrder

internal fun runMedia3Smoke(app: Instrumentation) {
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
                if (content == song) MediaItem.fromUri(Uri.fromFile(file)) else null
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
        app.runOnMainSync { adapter.apply(null) }
        await("stop") { adapter.sample() == null && player.mediaItemCount == 0 && !player.playWhenReady }
    } finally {
        app.runOnMainSync {
            adapter.close()
            player.release()
        }
        file.delete()
    }
}
