package io.github.infinifar.listenmesh.example

import android.media.MediaPlayer
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.os.SystemClock
import io.github.infinifar.listenmesh.*
import java.io.Closeable
import java.io.File
import java.util.concurrent.Executors
import kotlin.math.abs

/** Construct, drive and close on one playback looper. Use only one of the two control paths. */
class RoomPlayer private constructor(
    private val cache: File,
    private val account: OpenSubsonicAccount,
    private val onError: (String) -> Unit,
    private val manual: Manual?,
) : Closeable, PlayerAdapter {
    /** Bind to RoomClient. The SDK owns the timeline, drift control, readiness and advancement. */
    constructor(cache: File, account: OpenSubsonicAccount, onError: (String) -> Unit) :
        this(cache, account, onError, null)

    /** For callers that already drive room snapshots and clock probes themselves. */
    constructor(cache: File, account: OpenSubsonicAccount, local: LocalClock, clock: RoomClockEstimator,
                send: (ClientEnvelope) -> Unit, onError: (String) -> Unit, onEnded: (ULong) -> Unit = {}) :
        this(cache, account, onError, Manual(local, clock, send, onEnded))

    private class Manual(val local: LocalClock, val clock: RoomClockEstimator,
                         val send: (ClientEnvelope) -> Unit, val onEnded: (ULong) -> Unit) {
        val drift = PlaybackDriftController.audio()
    }

    // On Android 6, repeated setPlaybackParams calls during corrective seeks
    // can block the playback looper in native code. Keep explicit speed changes
    // and hard seeks, but use the unmodified room rate on this release.
    private fun supportedRate(nominal: UInt, corrected: UInt) =
        if (Build.VERSION.SDK_INT == Build.VERSION_CODES.M) nominal else corrected

    private val handler = Handler(checkNotNull(Looper.myLooper()))
    private val workers = Executors.newFixedThreadPool(2)
    private var head: Slot? = null
    private var next: Slot? = null
    private var epoch = 0uL
    private var revision = 0uL
    private var pending: Timeline? = null
    private var active: Timeline? = null
    private var lastReport: SetReady? = null
    private var closed = false

    private var requested: PlaybackTarget? = null
    private var align = false
    private var feedback: PlayerSample? = null
    private var measuredAt = 0L

    private inner class Slot(val entry: QueueEntry) : Closeable {
        val source = StreamingSource(cache)
        val transfer = account.Transfer(entry.content)
        val media = MediaPlayer()
        var prepared = false
        var seeking = false
        var seekRevision: ULong? = null
        var startingRevision: ULong? = null
        var startDeadline = 0L
        var startupPrefix = 0L
        var buffering = false
        var ended = false
        var generation: ULong? = null
        var speed = 1f
        var released = false
        val job = workers.submit {
            try {
                transfer.stream { input, length ->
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
                media.setOnPreparedListener {
                    if (!released) {
                        prepared = true
                        if (manual == null && this === head) scheduleRender()
                    }
                }
                media.setOnErrorListener { _, _, _ -> fail(); true }
                if (manual != null) media.setOnCompletionListener { completed() }
                media.setOnInfoListener { _, what, _ ->
                    val wasBuffering = buffering
                    if (what == MediaPlayer.MEDIA_INFO_BUFFERING_START) buffering = true
                    if (what == MediaPlayer.MEDIA_INFO_BUFFERING_END) buffering = false
                    if (manual == null && this === head && wasBuffering != buffering) scheduleRender()
                    false
                }
                media.setOnSeekCompleteListener {
                    seeking = false
                    if (!released && this === head) {
                        if (manual == null) {
                            if (seekRevision != requested?.generation) align = true
                            scheduleRender()
                        } else {
                            manual.drift.finishSeek()
                            handler.removeCallbacks(tick)
                            handler.post(tick)
                        }
                    }
                }
                media.setDataSource(source)
                media.prepareAsync()
            } catch (_: Exception) {
                fail()
            }
        }

        fun completed(forGeneration: ULong? = null) {
            // A callback may already be queued when playback is replaced or suspended.
            if (released || this !== head || !prepared || seeking || ended) return
            if (manual == null) {
                val target = requested ?: return
                if (target.generation != forGeneration || target.state != PlaybackState.PLAYING ||
                    align || media.isPlaying) return
                ended = true
                scheduleRender()
                return
            }
            val timeline = active ?: return
            if (pending != timeline || timeline.rate == 0u || media.isPlaying) return
            ended = true
            manual.onEnded(entry.entryId)
        }

        fun matches(other: QueueEntry) = entry.entryId == other.entryId &&
            entry.content.provider == other.content.provider && entry.content.id == other.content.id &&
            // A fingerprint is unsupported by this adapter. Keep a failed slot instead
            // of attempting to reopen the same rejected entry on every tick.
            (entry.content.fingerprint == null) == (other.content.fingerprint == null)

        fun fail() {
            if (released) return
            if (this === head) feedback = null
            close()
            onError(if (this === head) "Cannot play this track" else "Cannot preload the next track")
        }

        fun play(rate: UInt) {
            if (!media.isPlaying) media.start()
            val desired = rate.toFloat() / 1_000_000f
            if (speed != desired) {
                media.playbackParams = media.playbackParams.setSpeed(desired)
                speed = desired
            }
        }

        // NuPlayer can wait for a read-ahead at the end of the downloaded prefix
        // when seeking before start. Start a prepared stream first for offsets
        // below DriftThresholds::AUDIO's hard seek threshold, then track drift.
        fun startBeforeSeek(playing: Boolean, measured: ULong, target: ULong): Boolean =
            playing && !source.complete && !media.isPlaying &&
                maxOf(measured, target) - minOf(measured, target) < 220uL

        override fun close() {
            if (released) return
            released = true
            prepared = false
            transfer.cancel()
            job.cancel(true)
            source.close() // Unblock MediaDataSource.readAt before release waits on the decoder.
            media.release()
        }
    }

    /** Pass a coherent snapshot with its envelope version after the room reducer accepts it. */
    fun update(epoch: ULong, revision: ULong, snapshot: Snapshot) {
        check(manual != null && !closed && Looper.myLooper() == handler.looper)
        if (epoch < this.epoch || (epoch == this.epoch && revision < this.revision)) return
        require(snapshot.timeline.rev <= revision && snapshot.queueRev <= revision)
        require(snapshot.timeline.rate == 0u || snapshot.timeline.rate in 250_000u..4_000_000u)
        select(snapshot.queue.firstOrNull(), snapshot.queue.getOrNull(1))
        if (this.epoch != epoch || pending != snapshot.timeline) lastReport = null
        this.epoch = epoch
        this.revision = revision
        pending = snapshot.timeline
        handler.removeCallbacks(tick)
        if (head != null) handler.post(tick)
    }

    private fun select(current: QueueEntry?, preload: QueueEntry?) {
        val newHead = current?.let { entry ->
            // Retry a failed preload once on promotion, never on every room update.
            head?.takeIf { it.matches(entry) }
                ?: next?.takeIf { !it.released && it.matches(entry) }
                ?: Slot(entry)
        }
        val newNext = preload?.let { entry ->
            next?.takeIf { it !== newHead && it.matches(entry) } ?: Slot(entry)
        }
        if (head !== newHead) {
            head?.close()
            active = null
            manual?.drift?.finishSeek()
            lastReport = null
        }
        if (next !== newHead && next !== newNext) next?.close()
        head = newHead
        next = newNext
    }

    // RoomClient calls these methods while driving the room. Keep decoder operations and
    // notifications outside the callbacks; a seek pulse must survive a pending prepare.
    override fun apply(target: PlaybackTarget?) {
        if (closed || manual != null) return
        if (target == null || target.generation != requested?.generation) {
            feedback = null
            align = target != null && (align || target.seek)
        }
        requested = target
        scheduleRender()
    }

    override fun sample(): PlayerSample? {
        val target = requested ?: return null
        val state = feedback ?: return PlayerSample(target.generation, 0uL, false, null, false)
        if (!state.ready || target.state != PlaybackState.PLAYING) return state
        // Project the last decoder reading to this tick rather than reporting a tick-old position.
        val elapsed = SystemClock.elapsedRealtime() - measuredAt
        val advance = elapsed.toULong() * supportedRate(target.nominalRate, target.rate).toULong() / 1_000_000uL
        return state.copy(positionMs = state.positionMs + advance)
    }

    private fun scheduleRender() {
        handler.removeCallbacks(render)
        if (!closed) handler.post(render)
    }

    private val render = Runnable {
        if (closed) return@Runnable
        val target = requested
        try {
            select(target?.current, target?.next)
            val slot = head ?: return@Runnable
            if (target == null || !slot.prepared) return@Runnable
            val media = slot.media
            val playing = target.state == PlaybackState.PLAYING && target.rate != 0u
            // Stop audio immediately on a room pause, even if a corrective
            // seek is waiting for the stream. Only the next seek has to wait.
            if (!playing && media.isPlaying) media.pause()
            if (slot.seeking) return@Runnable
            if (target.generation != slot.generation) {
                slot.generation = target.generation
                slot.ended = false
                val generation = target.generation
                media.setOnCompletionListener { slot.completed(generation) }
            }
            val duration = media.duration.takeIf { it > 0 }?.toULong()
            val beyond = duration != null && target.positionMs >= duration
            val measured = media.currentPosition.coerceAtLeast(0).toULong()
            measuredAt = SystemClock.elapsedRealtime()
            if (beyond) {
                // A late join at EOF has no running decoder to produce a completion callback.
                if (playing && !media.isPlaying) slot.ended = true
            } else if (align && measured != target.positionMs &&
                !slot.startBeforeSeek(playing, measured, target.positionMs)) {
                if (target.positionMs > Int.MAX_VALUE.toULong()) return@Runnable
                align = false
                slot.seeking = true
                slot.seekRevision = target.generation
                media.seekTo(target.positionMs.toInt())
                return@Runnable
            } else if (playing && !slot.ended) {
                slot.play(supportedRate(target.nominalRate, target.rate))
            }
            align = false
            feedback = PlayerSample(target.generation, measured, !beyond && !slot.buffering && !slot.ended,
                duration?.takeIf { slot.source.complete }, slot.ended)
        } catch (_: Exception) {
            feedback = null
            head?.fail() ?: onError("Cannot prepare this track")
        }
    }

    private val tick = object : Runnable {
        override fun run() {
            val driver = manual ?: return
            val slot = head ?: return
            val timeline = pending ?: return
            val now = driver.clock.localToRoom(driver.local.nowNs())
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
                driver.send(ClientEnvelope(protocolVersion(), epoch, revision, ClientMessage.SetReady(report)))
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
        // NuPlayer can report zero before its first sample. Even after it
        // advances, a corrective seek can block on read-ahead if the same
        // partial stream is still waiting for the next network write.
        if (playing && !slot.source.complete && slot.startingRevision == timeline.rev) {
            if (measured == 0uL && SystemClock.elapsedRealtime() < slot.startDeadline) return false
            if (media.isPlaying && slot.source.available == slot.startupPrefix) {
                return measured > 0uL && !slot.buffering
            }
        }
        slot.startingRevision = null
        val state = if (playing && media.isPlaying) PlaybackState.PLAYING else PlaybackState.PAUSED
        val correction = checkNotNull(manual).drift.update(state, measured, target)
        // A delayed first tick can move a scheduled near-zero start across
        // the seek threshold. Only allow this within the startup window.
        val startFirst = slot.startBeforeSeek(playing, measured, target) ||
            (changed && measured == 0uL && now - timeline.baseHostTime < 500_000_000uL &&
                slot.startBeforeSeek(playing, measured, timeline.basePosMs))
        // A late join must start after the first seek. The moving target will
        // otherwise advance again while a paused decoder is settling.
        if (correction is Correction.Seek || (!media.isPlaying && !startFirst &&
            slot.seekRevision != timeline.rev && abs(measured.toLong() - target.toLong()) > 40)) {
            slot.seeking = true
            slot.seekRevision = timeline.rev
            media.seekTo(target.toInt())
            return false
        }
        if (playing) {
            if (measured == 0uL && startFirst) {
                slot.startupPrefix = slot.source.available
                slot.startingRevision = timeline.rev
                slot.startDeadline = SystemClock.elapsedRealtime() + 500
            }
            val delta = (correction as? Correction.Slew)?.rateDeltaMicros ?: 0
            slot.play(supportedRate(timeline.rate, (timeline.rate.toInt() + delta).toUInt()))
        }
        return !slot.buffering
    }

    internal val positionMs get() = head?.takeIf { it.prepared }?.media?.currentPosition
    internal val isPlaying get() = head?.takeIf { it.prepared }?.media?.isPlaying == true
    internal val playbackSpeed get() = head?.takeIf { it.prepared }?.media?.playbackParams?.speed ?: 0f
    internal val nextPrepared get() = next?.prepared == true
    internal val fullyDownloaded get() = head?.source?.complete == true
    internal val completionCallback get() = head?.let { slot ->
        val generation = slot.generation
        return@let { slot.completed(generation) }
    }

    override fun close() {
        check(Looper.myLooper() == handler.looper)
        closed = true
        feedback = null
        requested = null
        handler.removeCallbacks(tick)
        handler.removeCallbacks(render)
        head?.close()
        next?.close()
        workers.shutdownNow()
        manual?.drift?.close()
    }
}
