package io.github.infinifar.listenmesh.example

import android.os.Handler
import android.os.Looper
import androidx.media3.common.MediaItem
import androidx.media3.common.Player
import androidx.media3.exoplayer.ExoPlayer
import io.github.infinifar.listenmesh.Content
import io.github.infinifar.listenmesh.PlaybackState
import io.github.infinifar.listenmesh.PlaybackTarget
import io.github.infinifar.listenmesh.PlayerAdapter
import io.github.infinifar.listenmesh.PlayerSample
import io.github.infinifar.listenmesh.QueueEntry
import java.io.Closeable

/**
 * Give the room exclusive control of a local, app-owned ExoPlayer on its application looper.
 * Resolve tracks from trusted local configuration without blocking. ExoPlayer loads the bytes.
 */
class Media3RoomPlayer(
    private val player: ExoPlayer,
    private val onError: (String) -> Unit = {},
    private val resolve: (Content) -> MediaItem?,
) : PlayerAdapter, Closeable {
    private val handler = Handler(player.applicationLooper)
    private var current: QueueEntry? = null
    private var latest: PlaybackTarget? = null
    private var attempt = 0L
    private var generation = 0uL
    private var playing = false
    private var failed = false
    private var closed = false

    init {
        check(Looper.myLooper() == handler.looper)
    }

    private fun stop() {
        player.pause()
        player.stop()
        player.clearMediaItems()
    }

    private fun fail() {
        if (failed) return
        failed = true
        runCatching { stop() }
        // App code may call RoomClient, so deliver errors outside its callback.
        val id = attempt
        handler.post { if (!closed && attempt == id && failed) onError("Cannot play this track") }
    }

    /** Resolve a failed entry once at its latest room position after access is restored. */
    fun retry(): Boolean {
        check(Looper.myLooper() == handler.looper)
        val target = latest ?: return false
        if (closed || !failed) return false
        current = null
        apply(target)
        return !failed
    }

    override fun apply(target: PlaybackTarget?) {
        if (closed) return
        latest = target
        try {
            if (target == null) {
                current = null
                failed = false
                stop()
                return
            }
            val previous = current
            val entry = target.current
            val replace = previous == null || previous.entryId != entry.entryId ||
                previous.content.provider != entry.content.provider || previous.content.id != entry.content.id ||
                previous.content.fingerprint?.algorithm != entry.content.fingerprint?.algorithm ||
                !previous.content.fingerprint?.value.contentEquals(entry.content.fingerprint?.value)
            val align = target.seek && generation != target.generation
            generation = target.generation
            playing = target.state == PlaybackState.PLAYING && target.rate != 0u
            if (replace) {
                attempt++
                current = entry
                failed = false
                stop()
            }
            if (failed) return
            if (target.positionMs > Long.MAX_VALUE.toULong()) return fail()
            if (replace) {
                val item = resolve(entry.content) ?: return fail()
                // The room alone advances the queue, including repeated songs.
                player.repeatMode = Player.REPEAT_MODE_OFF
                player.setMediaItem(item, target.positionMs.toLong())
                player.prepare()
            } else {
                if (player.playerError != null) return fail()
                if (!playing && player.playWhenReady) player.pause()
                if (align) player.seekTo(target.positionMs.toLong())
            }
            if (playing) {
                val speed = target.rate.toFloat() / 1_000_000f
                if (player.playbackParameters.speed != speed) player.setPlaybackSpeed(speed)
            }
            if (playing && !player.playWhenReady) player.play()
        } catch (_: Exception) {
            fail()
        }
    }

    override fun sample(): PlayerSample? {
        if (closed || current == null || failed) return null
        // Read the current item synchronously. No delayed listener can mark a replacement as ended.
        return try {
            if (player.playerError != null) {
                fail()
                return null
            }
            val state = player.playbackState
            PlayerSample(
                generation = generation,
                positionMs = player.contentPosition.coerceAtLeast(0).toULong(),
                ready = state == Player.STATE_READY && (!playing || player.isPlaying),
                bufferedUntil = player.contentBufferedPosition.takeIf { it >= 0 }?.toULong(),
                ended = playing && state == Player.STATE_ENDED,
            )
        } catch (_: Exception) {
            fail()
            null
        }
    }

    override fun close() {
        if (closed) return
        check(Looper.myLooper() == handler.looper)
        apply(null)
        closed = true
    }
}
