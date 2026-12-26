import io.github.infinifar.listenmesh.*
import java.io.File

fun main(args: Array<String>) {
    File(args.single()).useLines { println(runSdkSmoke(it)) }
}

fun runSdkSmoke(lines: Sequence<String>): String {
    var accepted = 0
    var rejected = 0
    for (line in lines) {
        if (line.isBlank() || line.startsWith('#')) continue
        val (name, hex) = line.split(' ', limit = 2)
        val bytes = hex.chunked(2).map { it.toInt(16).toByte() }.toByteArray()
        try {
            val encoded = if (name.startsWith("client.")) {
                val envelope = decodeClientEnvelope(bytes)
                if (name == "client.probe") {
                    check(envelope.epoch == 3uL && envelope.revision == 5uL)
                    val probe = (envelope.body as ClientMessage.Probe).v1
                    check(probe.seq == 1u && probe.t0 == 1_000_000_007uL)
                }
                if (name == "client.hello") {
                    val again = decodeClientEnvelope(bytes)
                    val firstId = (envelope.body as ClientMessage.Hello).v1.clientId
                    val secondId = (again.body as ClientMessage.Hello).v1.clientId
                    check(secondId in setOf(firstId)) { "Client ID lookup must compare values" }
                    check(envelope == again) { "Repeated Hello decoding must preserve equality" }
                }
                encodeClientEnvelope(envelope)
            } else {
                encodeServerEnvelope(decodeServerEnvelope(bytes))
            }
            check(!name.contains(".reject.")) { "Accepted invalid fixture $name" }
            check(bytes.contentEquals(encoded)) { "Changed bytes for $name" }
            accepted += 1
        } catch (error: LmpException) {
            check(name.contains(".reject.") && rejects(name, error)) { "Unexpected $name error $error" }
            rejected += 1
        }
    }
    check(accepted > 0 && rejected > 0)
    checkPlayback()
    checkRoomClient()
    return "Kotlin smoke passed $accepted wire vectors, $rejected rejection cases, and clock/playback checks"
}

private class RoomFixture : RoomTransport, PlayerAdapter {
    var opened: Pair<ULong, String>? = null
    var closed: Pair<ULong, Boolean>? = null
    val frames = mutableListOf<ByteArray>()
    var target: PlaybackTarget? = null

    override fun connect(connection: ULong, path: String) { opened = connection to path }
    override fun send(connection: ULong, frame: ByteArray): Boolean {
        if (connection != opened?.first) return false
        frames.add(frame)
        return true
    }
    override fun close(connection: ULong, leave: Boolean) { closed = connection to leave }
    override fun apply(target: PlaybackTarget?) { this.target = target }
    override fun sample(): PlayerSample? = target?.let {
        PlayerSample(it.generation, it.positionMs, true, 5_000uL, false)
    }
}

private fun checkRoomClient() {
    val link = roomInviteLink("demo", "east", "home")
    check(link == "listenmesh://join/v1/east/home/64656d6f")
    check(roomFromInvite(link, "east", "home") == "demo")
    val fixture = RoomFixture()
    val id = clientIdFromBytes(ByteArray(16) { it.toByte() })
    val track = Content("opensubsonic:friends", "song-1", null, null)
    val room = Snapshot("demo", Profile.CONTROL_ONLY, HostMode.SINGLE_HOST, id, PlaybackState.PAUSED,
        Timeline(0uL, 1_200uL, 0u, 5uL), listOf(QueueEntry(7uL, track, id)), 5uL,
        listOf(Member(id, false, null)))
    RoomClient(room.room, id, null, fixture, fixture).use { client ->
        client.start()
        val (connection, path) = checkNotNull(fixture.opened)
        check(path == "/rooms/64656d6f")
        client.opened(connection)
        fun sent() = fixture.frames.map { decodeClientEnvelope(it).body }
        fun receive(body: ServerMessage) = client.receive(connection,
            encodeServerEnvelope(ServerEnvelope(protocolVersion(), 3uL, 5uL, body)))
        val initial = sent()
        check((initial[0] as ClientMessage.Hello).v1.clockReq.transport == ProbeTransport.STREAM)
        val proof = (initial[1] as ClientMessage.Extension).v1
        check(proof.name == "x.lmp.membership" && proof.payload.contentEquals(byteArrayOf(0)))
        receive(ServerMessage.Welcome(Welcome(3uL, room)))
        check(client.snapshot() == null)
        receive(ServerMessage.Extension(Extension("x.lmp.web-membership", ByteArray(32) { 1 })))
        check(client.snapshot() == room)
        client.suggest(track)
        client.tick()
        val messages = sent()
        check(messages.filterIsInstance<ClientMessage.Suggest>().single().v1.track == track)
        val probe = messages.filterIsInstance<ClientMessage.Probe>().first().v1
        receive(ServerMessage.ProbeReply(ProbeReply(probe.seq, probe.t0, 1_000_000_000uL, 1_000_000_000uL)))
        client.tick()
        val target = checkNotNull(fixture.target)
        check(target.current.content == track && target.positionMs == 1_200uL && target.state == PlaybackState.PAUSED)
        client.tick()
        check(sent().any { it is ClientMessage.SetReady && it.v1.ready })
        client.play()
        val intent = sent().filterIsInstance<ClientMessage.Intent>().single().v1
        check(intent.action == PlayAction.Play && intent.atHostTime != null)
        client.leave()
        check(fixture.closed == (connection to true) && fixture.target == null)
    }
}

private fun rejects(name: String, error: LmpException): Boolean = when (error) {
    is LmpException.UnsupportedVersion -> name.endsWith(".version")
    is LmpException.TrailingBytes -> name.endsWith(".trailing")
    is LmpException.InvalidExtensionName -> name.endsWith(".extension") || name.endsWith(".extension_character")
    is LmpException.MalformedEnvelope -> name.endsWith(".tag") || name.endsWith(".truncated")
    else -> false
}

private fun checkPlayback() {
    val envelope = ClientEnvelope(protocolVersion(), ULong.MAX_VALUE, ULong.MAX_VALUE,
        ClientMessage.Probe(Probe(UInt.MAX_VALUE, ULong.MAX_VALUE)))
    check(decodeClientEnvelope(encodeClientEnvelope(envelope)) == envelope)
    val idBytes = ByteArray(16) { (0xa0 + it).toByte() }
    val clientId = clientIdFromBytes(idBytes)
    check(clientIdToBytes(clientId).contentEquals(idBytes))
    check(clientId != clientIdFromBytes(ByteArray(16)))
    try {
        clientIdFromBytes(ByteArray(15))
        error("Accepted a short client ID")
    } catch (_: LmpException.InvalidClientId) {
    }

    LocalClock().use { local ->
        val start = local.nowNs()
        check(local.nowNs() >= start)
    }
    RoomClockEstimator().use { clock ->
        val reply = ProbeReply(1u, 1_000_000_000uL, 8_004_000_000uL, 8_005_000_000uL)
        val estimate = clock.addProbeReply(reply, 1_009_000_000uL, ProbeTransport.DATAGRAM)
        check(estimate.minRttNs == 8_000_000uL)
        check(clock.localToRoom(2_000_000_000uL) == 9_000_000_000uL)
        val stream = clock.addProbeReply(reply, 1_009_000_000uL, ProbeTransport.STREAM)
        check(stream.samplesUsed == 2uL)
        clock.clear()
        check(clock.estimate() == null)
    }

    val timeline = Timeline(3_000_000_000uL, 2_000uL, 1_250_000u, 3uL)
    check(positionAt(timeline, 5_000_000_000uL) == 4_500uL)
    PlaybackDriftController.audio().use { drift ->
        val slew = Correction.Slew(-2_500)
        check(drift.update(PlaybackState.PLAYING, 2_006uL, 2_000uL) == slew)
        check(drift.update(PlaybackState.PLAYING, 2_221uL, 2_000uL) == Correction.Seek(2_000uL))
        check(drift.update(PlaybackState.PLAYING, 2_006uL, 2_000uL) == Correction.None)
        drift.finishSeek()
        check(drift.update(PlaybackState.PLAYING, 2_006uL, 2_000uL) == slew)
    }
}
