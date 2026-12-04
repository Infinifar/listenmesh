import { RoomAudio } from "./audio.mjs";
import { RoomClient } from "./client.mjs";

const byId = id => document.getElementById(id);
const form = byId("join");
const joinButton = form.querySelector("button");
const status = byId("status");
const error = byId("error");
const file = byId("file");
let client = null;
let audio = null;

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
    const track = client.snapshot.queue[0];
    byId("track").textContent = track
        ? `${track.id}${audio?.matching ? "" : " · Choose the matching local file"}`
        : "Queue a local audio file to start.";
    byId("add").disabled = !audio?.content || !client.transport || audio.matching;
    const canPlay = client.canControl && audio?.matching && estimate?.count >= 3;
    for (const id of ["play", "pause", "seek"]) byId(id).disabled = !canPlay;
}

function showError(cause) {
    error.hidden = false;
    error.textContent = cause.message;
}

async function invoke(action) {
    error.hidden = true;
    try { await action(); } catch (cause) { showError(cause); }
    refresh();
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
    file.value = "";
    refresh();
    await player?.close();
}

file.addEventListener("change", () => invoke(async () => {
    if (!file.files.length) return;
    file.disabled = true;
    try { await audio.load(file.files[0]); } finally { file.disabled = false; }
}));
byId("add").addEventListener("click", () => invoke(() => client.suggest(audio.content)));
byId("play").addEventListener("click", () => invoke(() => client.intent(0)));
byId("pause").addEventListener("click", () => invoke(() => client.intent(1)));
byId("seek").addEventListener("click", () => invoke(() => {
    const position = byId("position");
    if (!position.validity.valid || !Number.isFinite(position.valueAsNumber)) throw new Error("Enter a seek position in seconds.");
    return client.intent(2, BigInt(Math.round(position.valueAsNumber * 1_000)));
}));
byId("leave").addEventListener("click", () => invoke(leave));
