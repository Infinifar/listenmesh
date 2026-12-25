import { RoomAudio } from "./audio.mjs";
import { RoomClient } from "./client.mjs";
import { OpenSubsonic } from "./opensubsonic.mjs";
import { RemotePlayer } from "./remote.mjs";
import { RATE_SCALE } from "./protocol.mjs";

const byId = id => document.getElementById(id);
const form = byId("join");
const joinButton = form.querySelector("button");
const status = byId("status");
const error = byId("error");
const file = byId("file");
const loadSong = byId("load-song");
let client = null;
let audio = null;
let skipping = null;

function refresh() {
    form.hidden = audio !== null;
    byId("playback").hidden = audio === null;
    if (!client?.snapshot) {
        status.textContent = client ? "Joining…" : "Disconnected";
        return;
    }
    const estimate = client.clock.estimate;
    const role = client.snapshot.host === client.id ? "host" : "listener";
    status.textContent = client.transport
        ? `${client.transport} · ${role} · ${client.snapshot.members.length} members · ${estimate ? `${estimate.minRttMs.toFixed(1)} ms RTT` : "synchronizing clock"}`
        : "Reconnecting…";
    const { queue, members, timeline, state } = client.snapshot;
    const track = queue[0];
    if (track) {
        const speed = state === 2 ? "Buffering" : state === 0 ? "Paused" : `${timeline.rate / RATE_SCALE}×`;
        status.textContent += ` · ${members.filter(member => member.ready).length} ready · ${speed}`;
        const hint = track.provider === "local" ? "Choose the matching local file" : `Load room track (${track.provider})`;
        byId("track").textContent = audio?.matching ? track.id : `${track.id} · ${hint}`;
    } else {
        byId("track").textContent = "Load a file or a music server song and add it to the queue.";
    }
    const loaded = audio?.status ?? (audio?.content ? `Loaded · ${audio.content.id}` : "");
    byId("loaded").textContent = file.disabled ? "Loading audio…" : loaded;
    byId("queue-song").disabled = file.disabled || !audio?.matching || !(audio instanceof RemotePlayer) || !client.transport;
    byId("add").disabled = file.disabled || !audio?.content || !client.transport || audio.matching;
    if (skipping && (!client.canControl || track?.entry !== skipping.entry ||
        (state === 2 && timeline.rev !== skipping.rev) || performance.now() >= skipping.until)) {
        skipping = null;
    }
    const canControl = client.canControl && estimate?.count >= 3 && !skipping;
    const canPlay = canControl && audio?.matching && !client.snapshot.awaitingTimeline;
    const transitionPending = canPlay && client.clock.roomAt(performance.now()) < timeline.base;
    byId("play").disabled = !canPlay || state !== 0 || transitionPending;
    byId("pause").disabled = !canPlay || state !== 1 || transitionPending;
    byId("seek").disabled = !canPlay;
    byId("skip").disabled = !canControl || !track;
    // The server announces Play before it takes effect and accepts SetRate only during playback.
    byId("set-rate").disabled = !canPlay || state !== 1 || transitionPending;
}

function showError(cause) {
    error.hidden = false;
    error.textContent = cause.message;
}

async function invoke(action) {
    error.hidden = true;
    try { return await action(); } catch (cause) {
        if (cause.name !== "AbortError") showError(cause);
        return false;
    } finally {
        refresh();
    }
}

form.addEventListener("submit", event => {
    event.preventDefault();
    joinButton.disabled = true;
    invoke(async () => {
        try {
            const token = byId("token").files[0];
            const joinToken = token ? new Uint8Array(await token.arrayBuffer()) : null;
            client = new RoomClient(byId("origin").value, byId("room").value, { joinToken });
            client.addEventListener("update", refresh);
            client.addEventListener("error", event => {
                showError(event.detail);
                leave().catch(showError);
            });
            refresh();
            await client.join();
            audio = new RoomAudio(client);
        } catch (cause) {
            await leave();
            throw cause;
        } finally {
            joinButton.disabled = false;
        }
    });
});

async function leave() {
    client?.removeEventListener("update", refresh);
    client?.close();
    const player = audio;
    client = audio = null;
    skipping = null;
    file.value = "";
    byId("api-key").value = byId("song-id").value = "";
    refresh();
    await player?.close();
}

async function load(read) {
    file.disabled = loadSong.disabled = true;
    refresh();
    try { await read(); } finally { file.disabled = loadSong.disabled = false; }
}

file.addEventListener("change", () => {
    const selected = file.files[0];
    if (selected) invoke(() => load(async () => {
        if (audio instanceof RemotePlayer) {
            audio.close();
            audio = new RoomAudio(client);
        }
        await audio.load(selected);
    }));
});
loadSong.addEventListener("click", () => invoke(async () => {
    const music = new OpenSubsonic({
        server: byId("server").value,
        library: byId("library").value,
        apiKey: byId("api-key").value,
    });
    const songId = byId("song-id").value;
    const head = client.snapshot.queue[0];
    if (head && songId && head.id !== songId) throw new Error("Use Queue another song to keep the current track playing.");
    const track = head ?? (songId ? music.reference(songId) : null);
    if (!track) throw new Error("Enter a song ID to start the queue.");
    if (!music.accepts(track)) throw new Error("This track does not match the configured library.");
    const previous = audio;
    audio = new RemotePlayer(client, music, track, {
        changed: refresh, error: showError, ended: () => invoke(() => skip(true)),
    });
    await previous.close();
    file.value = byId("song-id").value = "";
}));
byId("queue-song").addEventListener("click", () => invoke(async () => {
    const input = byId("song-id");
    await client.suggest(audio.reference(input.value));
    input.value = "";
}));
byId("add").addEventListener("click", () => invoke(() => client.suggest(audio.content)));
byId("play").addEventListener("click", () => invoke(() => client.intent(0)));
byId("pause").addEventListener("click", () => invoke(() => client.intent(1)));
async function skip(immediate) {
    if (skipping || !client.canControl || !client.snapshot.queue.length) return false;
    // Avoid sending an intent for the outgoing track. Release controls if the server ignores Next.
    const { queue, timeline } = client.snapshot;
    const request = { entry: queue[0].entry, rev: timeline.rev, until: performance.now() + 3_000 };
    skipping = request;
    refresh();
    try { await client.intent(3, undefined, { immediate }); } catch (error) {
        if (skipping !== request) return false;
        skipping = null;
        throw error;
    }
    return true;
}
byId("skip").addEventListener("click", () => invoke(() => skip(false)));
byId("set-rate").addEventListener("click", () => invoke(() => client.intent(4, Number(byId("rate").value) * RATE_SCALE)));
byId("seek").addEventListener("click", () => invoke(() => {
    const position = byId("position");
    if (!position.validity.valid || !Number.isFinite(position.valueAsNumber)) throw new Error("Enter a seek position in seconds.");
    return client.intent(2, BigInt(Math.round(position.valueAsNumber * 1_000)));
}));
byId("leave").addEventListener("click", () => invoke(leave));
