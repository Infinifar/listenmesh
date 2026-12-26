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
    player: ExoPlayer,
    private val onError: (String) -> Unit = {},
    private val resolve: (Content) -> MediaItem?,
) : PlayerAdapter, Closeable {
    /** Single-engine streaming. Install this same factory on the supplied player. */
    constructor(player: ExoPlayer, streams: OpenSubsonicMedia3, onError: (String) -> Unit = {}) :
        this(player, onError, streams::mediaItem) {
        cancelLoad = { streams.cancelPending() }
    }

    companion object {
        /** Opt into a second paused decoder. Both engines must use the same application looper. */
        fun withPreloading(
            player: ExoPlayer,
            standby: ExoPlayer,
            onError: (String) -> Unit = {},
            cancelLoad: (ExoPlayer) -> Unit = {},
            resolve: (Content) -> MediaItem?,
        ): Media3RoomPlayer {
            require(player !== standby && player.applicationLooper == standby.applicationLooper)
            val adapter = Media3RoomPlayer(player, onError, resolve)
            adapter.cancelLoad = cancelLoad
            adapter.clear(standby)
            adapter.spare = standby
            return adapter
        }
    }

    private val handler = Handler(player.applicationLooper)
    private var spare: ExoPlayer? = null
    private var cancelLoad: (ExoPlayer) -> Unit = {}
    private var prefetched: QueueEntry? = null
    private var promotedWhileLoading = false
    private var current: QueueEntry? = null
    private var latest: PlaybackTarget? = null
    private var attempt = 0L
    private var generation = 0uL
    private var playing = false
    private var failed = false
    private var interrupted = false
    private var resuming = false
    private var closed = false

    /** May change when the room promotes a preloaded entry. Read on the playback looper. */
    var activePlayer: ExoPlayer = player
        private set

    private var notifiedPlayer = player
    private val notifyPlayer = Runnable {
        if (!closed && notifiedPlayer !== activePlayer) {
            notifiedPlayer = activePlayer
            onActivePlayerChanged?.invoke(activePlayer)
        }
    }

    /** Bind the initial activePlayer directly. Later swaps are delivered outside RoomClient callbacks. */
    var onActivePlayerChanged: ((ExoPlayer) -> Unit)? = null
        set(value) {
            check(Looper.myLooper() == handler.looper && !closed)
            handler.removeCallbacks(notifyPlayer)
            notifiedPlayer = activePlayer
            field = value
        }

    init {
        check(Looper.myLooper() == handler.looper)
    }

    private fun clear(engine: ExoPlayer) {
        val loaded = engine.mediaItemCount > 0
        engine.pause()
        engine.stop()
        engine.clearMediaItems()
        if (loaded) runCatching { cancelLoad(engine) }
    }

    private fun matches(a: QueueEntry?, b: QueueEntry?): Boolean {
        if (a == null || b == null) return a == b
        return a.entryId == b.entryId && a.content.provider == b.content.provider && a.content.id == b.content.id &&
            a.content.fingerprint?.algorithm == b.content.fingerprint?.algorithm &&
            a.content.fingerprint?.value.contentEquals(b.content.fingerprint?.value)
    }

    private fun prepare(engine: ExoPlayer, entry: QueueEntry, position: Long): Boolean {
        val item = resolve(entry.content) ?: return false
        engine.repeatMode = Player.REPEAT_MODE_OFF
        engine.setMediaItem(item, position)
        engine.prepare()
        return true
    }

    private fun preload(next: QueueEntry?) {
        val standby = spare ?: return
        if (matches(next, prefetched)) return
        // Remember failed attempts too. Only promotion or a changed candidate should try again.
        prefetched = next
        try {
            clear(standby)
            if (next != null) prepare(standby, next, 0)
        } catch (_: Exception) {
            runCatching { clear(standby) }
        }
    }

    private fun replace(entry: QueueEntry, positionMs: ULong) {
        attempt++
        current = entry
        failed = false
        promotedWhileLoading = false
        if (positionMs > Long.MAX_VALUE.toULong()) return fail()
        val position = positionMs.toLong()
        clear(activePlayer)
        val standby = spare
        if (standby != null && matches(entry, prefetched)) {
            prefetched = null
            if (standby.playerError == null && standby.mediaItemCount == 1 &&
                (standby.playbackState == Player.STATE_READY || standby.playbackState == Player.STATE_BUFFERING)) {
                spare = activePlayer
                activePlayer = standby
                // Deliver only the last swap in this looper turn. A later
                // foreground retry on the same engine still needs the UI rebind.
                handler.removeCallbacks(notifyPlayer)
                if (onActivePlayerChanged != null) handler.post(notifyPlayer)
                promotedWhileLoading = standby.playbackState == Player.STATE_BUFFERING
                if (position != 0L) standby.seekTo(position)
                return
            }
            clear(standby)
        }
        if (!prepare(activePlayer, entry, position)) fail()
    }

    private fun fail() {
        if (failed) return
        failed = true
        preload(null)
        runCatching { clear(activePlayer) }
        // App code may call RoomClient, so deliver errors outside its callback.
        val id = attempt
        handler.post { if (!closed && attempt == id && failed) onError("Cannot play this track") }
    }

    /** Pause on focus loss. On restoration wait for the next fresh room target before playing. */
    fun setInterrupted(value: Boolean) {
        check(Looper.myLooper() == handler.looper)
        if (closed || interrupted == value) return
        interrupted = value
        resuming = true
        if (value) {
            activePlayer.pause()
            preload(null)
        }
    }

    /** Resolve a failed entry once at its latest room position after access is restored. */
    fun retry(): Boolean {
        check(Looper.myLooper() == handler.looper)
        val target = latest ?: return false
        if (closed || !failed || resuming) return false
        current = null
        apply(target)
        return !failed
    }

    override fun apply(target: PlaybackTarget?) {
        if (closed) return
        latest = target
        try {
            if (target == null || interrupted) {
                if (target == null || (current != null && !matches(current, target.current))) {
                    current = null
                    failed = false
                    preload(null)
                    clear(activePlayer)
                }
                return
            }
            val entry = target.current
            val align = resuming || (target.seek && generation != target.generation)
            resuming = false
            generation = target.generation
            playing = target.state == PlaybackState.PLAYING && target.rate != 0u
            if (!matches(current, entry) || (promotedWhileLoading && activePlayer.playerError != null)) {
                // If a speculative load failed during promotion, allow one foreground attempt.
                replace(entry, target.positionMs)
            } else {
                if (failed) return
                if (target.positionMs > Long.MAX_VALUE.toULong() || activePlayer.playerError != null) return fail()
                if (!playing && activePlayer.playWhenReady) activePlayer.pause()
                if (align) activePlayer.seekTo(target.positionMs.toLong())
            }
            if (failed) return
            if (playing) {
                val speed = target.rate.toFloat() / 1_000_000f
                if (activePlayer.playbackParameters.speed != speed) activePlayer.setPlaybackSpeed(speed)
                if (!activePlayer.playWhenReady) activePlayer.play()
            }
            preload(target.next)
        } catch (_: Exception) {
            fail()
        }
    }

    override fun sample(): PlayerSample? {
        if (closed || current == null || failed || resuming) return null
        // Read only the authorized engine. A stale completion or idle standby cannot advance the room.
        return try {
            val player = activePlayer
            if (player.playerError != null) {
                if (!promotedWhileLoading) fail()
                return null
            }
            val state = player.playbackState
            if (state == Player.STATE_READY) promotedWhileLoading = false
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
        onActivePlayerChanged = null
        closed = true
    }
}
