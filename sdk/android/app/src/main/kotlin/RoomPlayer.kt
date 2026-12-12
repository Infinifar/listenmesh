package io.github.infinifar.listenmesh.example

import android.media.MediaPlayer
import android.os.Handler
import android.os.Looper
import io.github.infinifar.listenmesh.*
import java.io.Closeable
import java.io.File
import java.util.concurrent.Executors
import kotlin.math.abs

/** One player per connection. Construct, update and close on the same playback looper. */
class RoomPlayer(
    private val cache: File,
    private val account: OpenSubsonicAccount,
    private val local: LocalClock,
    private val clock: RoomClockEstimator,
    private val send: (ClientEnvelope) -> Unit,
    private val onError: (String) -> Unit,
    private val onEnded: (ULong) -> Unit = {},
) : Closeable {
    private val handler = Handler(checkNotNull(Looper.myLooper()))
    private val workers = Executors.newFixedThreadPool(2)
    private val drift = PlaybackDriftController.audio()
    private var head: Slot? = null
    private var next: Slot? = null
    private var epoch = 0uL
    private var revision = 0uL
    private var pending: Timeline? = null
    private var active: Timeline? = null
    private var lastReport: SetReady? = null
    private var closed = false

    private inner class Slot(val entry: QueueEntry) : Closeable {
        val source = StreamingSource(cache)
        val media = MediaPlayer()
        var prepared = false
        var seeking = false
        var seekRevision: ULong? = null
        var buffering = false
        var ended = false
        var speed = 1f
        var released = false
        val job = workers.submit {
            try {
                account.stream(entry.content) { input, length ->
                    source.receive(input, length) { handler.post { prepare() } }
                }
            } catch (_: Exception) {
                source.close() // Wake a decoder waiting for more bytes.
                handler.post { fail() }
            }
        }

        private fun prepare() {
            if (released) return
            try {
                media.setOnPreparedListener { prepared = true }
                media.setOnErrorListener { _, _, _ -> fail(); true }
                media.setOnCompletionListener { completed() }
                media.setOnInfoListener { _, what, _ ->
                    if (what == MediaPlayer.MEDIA_INFO_BUFFERING_START) buffering = true
                    if (what == MediaPlayer.MEDIA_INFO_BUFFERING_END) buffering = false
                    false
                }
                media.setOnSeekCompleteListener {
                    seeking = false
                    if (!released && this === head) {
                        drift.finishSeek()
                        handler.removeCallbacks(tick)
                        handler.post(tick)
                    }
                }
                media.setDataSource(source)
                media.prepareAsync()
            } catch (_: Exception) {
                fail()
            }
        }

        fun completed() {
            // A callback may already be queued when playback is replaced or suspended.
            val timeline = active ?: return
            if (released || this !== head || !prepared || seeking || ended || pending != timeline ||
                timeline.rate == 0u || media.isPlaying) return
            ended = true
            onEnded(entry.entryId)
        }

        fun matches(other: QueueEntry) = entry.entryId == other.entryId &&
            entry.content.provider == other.content.provider && entry.content.id == other.content.id &&
            entry.content.fingerprint == null && other.content.fingerprint == null

        fun fail() {
            if (released) return
            close()
            onError(if (this === head) "Cannot play this track" else "Cannot preload the next track")
        }

        override fun close() {
            if (released) return
            released = true
            prepared = false
            job.cancel(true)
            source.close() // Unblock MediaDataSource.readAt before release waits on the decoder.
            media.release()
        }
    }

    /** Pass a coherent snapshot with its envelope version after the room reducer accepts it. */
    fun update(epoch: ULong, revision: ULong, snapshot: Snapshot) {
        check(!closed && Looper.myLooper() == handler.looper)
        if (epoch < this.epoch || (epoch == this.epoch && revision < this.revision)) return
        require(snapshot.timeline.rev <= revision && snapshot.queueRev <= revision)
        require(snapshot.timeline.rate == 0u || snapshot.timeline.rate in 250_000u..4_000_000u)
        val newHead = snapshot.queue.firstOrNull()?.let { entry ->
            // Retry a failed preload once on promotion, never on every room update.
            head?.takeIf { it.matches(entry) }
                ?: next?.takeIf { !it.released && it.matches(entry) }
                ?: Slot(entry)
        }
        val newNext = snapshot.queue.getOrNull(1)?.let { entry ->
            next?.takeIf { it !== newHead && it.matches(entry) } ?: Slot(entry)
        }
        if (head !== newHead) {
            head?.close()
            active = null
            drift.finishSeek()
            lastReport = null
        }
        if (next !== newHead && next !== newNext) next?.close()
        head = newHead
        next = newNext
        if (this.epoch != epoch || pending != snapshot.timeline) lastReport = null
        this.epoch = epoch
        this.revision = revision
        pending = snapshot.timeline
        handler.removeCallbacks(tick)
        if (head != null) handler.post(tick)
    }

    private val tick = object : Runnable {
        override fun run() {
            val slot = head ?: return
            val timeline = pending ?: return
            val now = clock.localToRoom(local.nowNs())
            val due = now != null && now >= timeline.baseHostTime
            val changed = due && active != timeline
            if (due) active = timeline
            val current = active
            var ready = false
            var until: ULong? = null
            try {
                if (slot.prepared) {
                    if (now == null || current == null) {
                        if (slot.media.isPlaying) slot.media.pause()
                    } else if (!slot.seeking) {
                        ready = synchronize(slot, current, now, changed)
                        if (ready && slot.source.complete && slot.media.duration > 0) {
                            until = slot.media.duration.toULong()
                        }
                    }
                }
            } catch (_: Exception) {
                slot.fail()
            }
            // Never acknowledge a future group seek with the old decoder's readiness.
            val report = SetReady(ready, until)
            if (!closed && due && report != lastReport) {
                lastReport = report
                send(ClientEnvelope(protocolVersion(), epoch, revision, ClientMessage.SetReady(report)))
            }
            val delay = if (now == null || due) 80L else
                ((timeline.baseHostTime - now) / 1_000_000uL).coerceIn(1uL, 80uL).toLong()
            if (!closed) handler.postDelayed(this, delay)
        }
    }

    private fun synchronize(slot: Slot, timeline: Timeline, now: ULong, changed: Boolean): Boolean {
        val media = slot.media
        val target = positionAt(timeline, now)
        val playing = timeline.rate != 0u
        if (!playing && media.isPlaying) media.pause()
        val duration = media.duration
        if (duration > 0 && target >= duration.toULong()) {
            // A stopped decoder joining beyond EOF cannot emit onCompletion.
            // A running one still owns its tail and will notify us when it drains.
            if (playing) slot.completed()
            return false
        }
        if (changed) slot.ended = false
        if (slot.ended || target > Int.MAX_VALUE.toULong()) return false
        val measured = media.currentPosition.coerceAtLeast(0).toULong()
        val state = if (playing && media.isPlaying) PlaybackState.PLAYING else PlaybackState.PAUSED
        val correction = drift.update(state, measured, target)
        // A late join must start after the first seek. The moving target will
        // otherwise advance again while a paused decoder is settling.
        if (correction is Correction.Seek || (!media.isPlaying &&
            slot.seekRevision != timeline.rev && abs(measured.toLong() - target.toLong()) > 40)) {
            slot.seeking = true
            slot.seekRevision = timeline.rev
            media.seekTo(target.toInt())
            return false
        }
        if (playing) {
            if (!media.isPlaying) media.start()
            val delta = (correction as? Correction.Slew)?.rateDeltaMicros ?: 0
            val speed = (timeline.rate.toInt() + delta) / 1_000_000f
            if (slot.speed != speed) {
                media.playbackParams = media.playbackParams.setSpeed(speed)
                slot.speed = speed
            }
        }
        return !slot.buffering
    }

    internal val positionMs get() = head?.takeIf { it.prepared }?.media?.currentPosition
    internal val isPlaying get() = head?.takeIf { it.prepared }?.media?.isPlaying == true
    internal val playbackSpeed get() = head?.takeIf { it.prepared }?.media?.playbackParams?.speed ?: 0f
    internal val nextPrepared get() = next?.prepared == true
    internal val fullyDownloaded get() = head?.source?.complete == true
    internal val completionCallback get() = head?.let { it::completed }

    override fun close() {
        check(Looper.myLooper() == handler.looper)
        closed = true
        handler.removeCallbacks(tick)
        head?.close()
        next?.close()
        workers.shutdownNow()
        drift.close()
    }
}
