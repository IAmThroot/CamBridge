"use strict";

const $ = (id) => document.getElementById(id);
const preview = $("preview");

const S = {
  facing: "user",
  height: 720,          // short side of the capture: 720 or 1080
  orient: "landscape",  // "landscape" | "portrait"
  bitrate: 4000000,
  stream: null, pc: null, ws: null, sender: null, wake: null,
  starting: false,     // true while start() is in flight; the go button can cancel it
  statsTimer: null, prev: null,
  swapChain: Promise.resolve(), toastTimer: null,
  session: 0,           // bumped by every start() and stop(); async work from an older session must not touch the UI
};

class Cancelled extends Error {}

/* state: idle | busy | live | error  (styles in app.css) */
function setState(text, kind) {
  $("state").textContent = text;
  document.body.dataset.state = kind || "idle";
}

/* Short error message while the stream keeps running; the previous state returns afterwards. */
function flash(text) {
  const el = $("state");
  const prevText = el.textContent;
  const prevKind = document.body.dataset.state;
  setState(text, "error");
  clearTimeout(S.toastTimer);
  S.toastTimer = setTimeout(() => {
    if (el.textContent === text) setState(prevText, prevKind);
  }, 3500);
}

function releaseLock(lock) {
  try { Promise.resolve(lock.release()).catch(() => {}); } catch (_) {}
}

/* One place that takes the screen wake lock; the browser drops it when the page is hidden. */
async function acquireWake(session) {
  if (!navigator.wakeLock) return;
  try {
    const lock = await navigator.wakeLock.request("screen");
    if (S.session !== session || (S.wake && !S.wake.released)) { releaseLock(lock); return; }
    S.wake = lock;
    lock.addEventListener("release", () => { if (S.wake === lock) S.wake = null; });
  } catch (_) {}
}

function videoConstraints() {
  const long = S.height === 1080 ? 1920 : 1280;
  const portrait = S.orient === "portrait";
  return {
    facingMode: { ideal: S.facing },
    width: { ideal: portrait ? S.height : long },
    height: { ideal: portrait ? long : S.height },
    frameRate: { ideal: 30, max: 30 },
  };
}

function syncUi() {
  document.body.dataset.orient = S.orient;
  $("o-landscape").classList.toggle("on", S.orient === "landscape");
  $("o-portrait").classList.toggle("on", S.orient === "portrait");
  $("r720").classList.toggle("on", S.height === 720);
  $("r1080").classList.toggle("on", S.height === 1080);
  preview.classList.toggle("mirror", S.facing === "user");
}

function h264Codecs() {
  const caps = RTCRtpSender.getCapabilities && RTCRtpSender.getCapabilities("video");
  if (!caps) return [];
  const all = caps.codecs.filter((c) => c.mimeType.toLowerCase() === "video/h264");
  const mode1 = all.filter((c) => (c.sdpFmtpLine || "").includes("packetization-mode=1"));
  const list = mode1.length ? mode1 : all;
  const rank = (c) => {
    const m = /profile-level-id=([0-9a-f]{2})/i.exec(c.sdpFmtpLine || "");
    const p = m ? m[1].toLowerCase() : "";
    return p === "42" || p === "4d" ? 0 : 1;
  };
  return list.slice().sort((a, b) => rank(a) - rank(b));
}

function waitIce(pc, timeoutMs) {
  return new Promise((resolve) => {
    if (pc.iceGatheringState === "complete") return resolve();
    const t = setTimeout(resolve, timeoutMs);
    pc.addEventListener("icegatheringstatechange", () => {
      if (pc.iceGatheringState === "complete") { clearTimeout(t); resolve(); }
    });
  });
}

/* Opens the signalling socket; rejects instead of hanging when the PC does not answer. */
function openSocket(ms = 8000) {
  return new Promise((resolve, reject) => {
    const token = new URLSearchParams(location.search).get("token") || "";
    const wsUrl = `wss://${location.host}/ws${token ? `?token=${encodeURIComponent(token)}` : ""}`;
    const ws = new WebSocket(wsUrl);
    const timer = setTimeout(() => {
      try { ws.close(); } catch (_) {}
      reject(new Error("CamBridge did not respond"));
    }, ms);
    ws.onopen = () => { clearTimeout(timer); resolve(ws); };
    ws.onerror = () => { clearTimeout(timer); reject(new Error("Cannot reach CamBridge on your computer")); };
  });
}

/* Waits for the SDP answer; rejects on error, socket close or timeout so Start never stays stuck. */
function waitForAnswer(ws, ms = 10000) {
  return new Promise((resolve, reject) => {
    let timer = null;
    const finish = (fn, value) => {
      clearTimeout(timer);
      ws.onmessage = ws.onclose = ws.onerror = null;
      fn(value);
    };
    timer = setTimeout(() => finish(reject, new Error("CamBridge did not answer. Is it still running?")), ms);
    ws.onmessage = (ev) => {
      let m;
      try { m = JSON.parse(ev.data); } catch (_) { return; }
      if (m.type === "answer") finish(resolve, m.sdp);
      else if (m.type === "error") finish(reject, new Error(m.message));
    };
    ws.onclose = () => finish(reject, new Error("Connection to CamBridge closed"));
    ws.onerror = () => finish(reject, new Error("Connection to CamBridge failed"));
  });
}

/* The connection dropped: release the camera so the user can simply tap Start again. */
function connectionLost(message) {
  if (!S.pc) return;
  stop(true);
  setState(message, "error");
}

async function applyBitrate() {
  if (!S.sender) return;
  try {
    const p = S.sender.getParameters();
    if (!p.encodings || !p.encodings.length) p.encodings = [{}];
    p.encodings[0].maxBitrate = S.bitrate;
    p.encodings[0].maxFramerate = 30;
    p.degradationPreference = "maintain-framerate";
    await S.sender.setParameters(p);
  } catch (e) { console.warn("setParameters failed", e); }
}

function setControlsDisabled(disabled) {
  for (const id of ["flip", "r720", "r1080", "o-landscape", "o-portrait", "bitrate"]) {
    const el = $(id);
    if (el) el.disabled = disabled;
  }
}

async function start() {
  if (!window.isSecureContext || !navigator.mediaDevices) {
    setState("HTTPS required", "error");
    return;
  }
  const codecs = h264Codecs();
  if (!codecs.length) { setState("H.264 not supported", "error"); return; }

  // stop() bumps S.session, which cancels a startup that is still waiting on the browser or network.
  const session = ++S.session;
  const live = () => S.session === session;
  const check = () => { if (!live()) throw new Cancelled("cancelled"); };

  // Keep the go button enabled as a cancel control while startup is in
  // flight, so a stuck getUserMedia/socket wait never traps the user.
  S.starting = true;
  $("go").textContent = "Stop streaming";
  setControlsDisabled(true);
  try {
    setState("Starting camera…", "busy");
    // Video only: the PC's own microphone is used in Discord/Teams/OBS.
    const stream = await navigator.mediaDevices.getUserMedia({ video: videoConstraints(), audio: false });
    if (!live()) { stream.getTracks().forEach((t) => t.stop()); throw new Cancelled("cancelled"); }
    S.stream = stream;
    preview.srcObject = stream;

    setState("Connecting…", "busy");
    const ws = await openSocket();
    if (!live()) { try { ws.close(); } catch (_) {} throw new Cancelled("cancelled"); }
    S.ws = ws;
    ws.onclose = () => { if (live()) connectionLost("Disconnected from CamBridge. Tap Start to retry"); };

    const pc = new RTCPeerConnection({ iceServers: [], bundlePolicy: "max-bundle" });
    S.pc = pc;
    pc.onconnectionstatechange = () => {
      if (!live()) return;
      const st = pc.connectionState;
      if (st === "connected") setState("Streaming", "live");
      else if (st === "failed") connectionLost("Connection failed. Tap Start to retry");
      else if (st === "disconnected") setState("Connection interrupted…", "busy");
      else if (st === "connecting") setState("Connecting…", "busy");
    };

    const vtrack = stream.getVideoTracks()[0];
    vtrack.contentHint = "motion";
    const tr = pc.addTransceiver(vtrack, { direction: "sendonly", streams: [stream] });
    S.sender = tr.sender;
    tr.setCodecPreferences(codecs);

    await pc.setLocalDescription(await pc.createOffer());
    check();
    await waitIce(pc, 2500);
    check();

    if (ws.readyState !== WebSocket.OPEN) throw new Error("Connection to CamBridge closed");
    const answer = waitForAnswer(ws);
    answer.catch(() => {});          // the await below reports it; avoids an unhandled rejection if send() throws
    ws.send(JSON.stringify({ type: "offer", sdp: pc.localDescription.sdp }));
    const sdp = await answer;
    check();
    // Re-attach close handler after waitForAnswer clears ws.onclose.
    ws.onclose = () => { if (live()) connectionLost("Disconnected from CamBridge. Tap Start to retry"); };
    if (ws.readyState !== WebSocket.OPEN) throw new Error("Connection to CamBridge closed");
    await pc.setRemoteDescription({ type: "answer", sdp });
    check();
    await applyBitrate();
    check();

    await acquireWake(session);      // releases the lock itself if the session ended meanwhile
    check();

    startStats();
    $("go").textContent = "Stop streaming";
  } catch (e) {
    // Cancelled (or superseded): stop() already cleaned up and updated the UI.
    if (e instanceof Cancelled || !live()) return;
    console.error(e);
    stop(true);
    setState(e.name === "NotAllowedError" ? "Camera permission denied" : (e.message || "Error"), "error");
  } finally {
    // Only the live session may reset startup UI. A cancelled/superseded
    // start was already cleaned up by stop() (or a newer start owns the UI).
    if (live()) {
      S.starting = false;
      $("go").disabled = false;
      setControlsDisabled(false);
    }
  }
}

function stop(keepState) {
  S.session++;                       // cancels any startup or camera switch still in flight
  S.starting = false;
  $("go").disabled = false;
  setControlsDisabled(false);
  clearInterval(S.statsTimer); S.statsTimer = null; S.prev = null;
  if (S.ws) {
    S.ws.onmessage = S.ws.onclose = S.ws.onerror = null;
    try { S.ws.send(JSON.stringify({ type: "bye" })); } catch (_) {}
    try { S.ws.close(); } catch (_) {}
  }
  if (S.pc) { S.pc.onconnectionstatechange = null; S.pc.close(); }
  if (S.stream) S.stream.getTracks().forEach((t) => t.stop());
  if (S.wake) releaseLock(S.wake);
  S.ws = S.pc = S.stream = S.sender = S.wake = null;
  preview.srcObject = null;
  $("stats").textContent = "";
  $("go").textContent = "Start streaming";
  if (!keepState) setState("Ready", "idle");
}

/*
 * Replace the camera track without renegotiating (replaceTrack keeps the call alive).
 * The new track is added to S.stream immediately, so Stop always releases it. Whenever the session
 * changed while the browser was busy, the old switch releases what it opened and leaves the UI alone.
 */
async function replaceCamera() {
  const session = S.session;
  const stream = S.stream;
  const sender = S.sender;
  stream.getVideoTracks().forEach((t) => { t.stop(); stream.removeTrack(t); }); // iOS: free the camera first
  let track = null;
  try {
    const fresh = await navigator.mediaDevices.getUserMedia({ video: videoConstraints(), audio: false });
    track = fresh.getVideoTracks()[0];
    if (S.session !== session) { track.stop(); return; }
    track.contentHint = "motion";
    stream.addTrack(track);
    await sender.replaceTrack(track);
    if (S.session !== session) { track.stop(); return; }   // do not put an old stream into a newer session's preview
    preview.srcObject = stream;
    await applyBitrate();
  } catch (e) {
    if (track) { track.stop(); stream.removeTrack(track); }
    throw e;
  }
}

/* Apply a camera/resolution/orientation change; on failure go back to the previous camera. */
function applyCamera(change) {
  const tapSession = S.session;            // the session the user was looking at when they tapped
  const task = async () => {
    if (S.session !== tapSession) return;  // stopped or restarted while queued: drop the stale request
    const session = S.session;
    const before = { facing: S.facing, height: S.height, orient: S.orient };
    change();
    syncUi();
    if (!S.stream || !S.sender) return;
    try {
      await replaceCamera();
    } catch (e) {
      if (S.session !== session) return;   // the session ended meanwhile; the settings now belong to the next one
      console.error("camera switch failed", e);
      Object.assign(S, before);
      syncUi();
      if (!S.stream || !S.sender) return;
      try {
        await replaceCamera();
        if (S.session === session) flash("Camera switch failed. Kept the previous camera.");
      } catch (e2) {
        if (S.session !== session) return;
        console.error("camera restore failed", e2);
        connectionLost("Camera lost. Tap Start to retry.");
      }
    }
  };
  S.swapChain = S.swapChain.then(task).catch((e) => console.error(e));
  return S.swapChain;
}

function startStats() {
  const session = S.session;
  S.statsTimer = setInterval(async () => {
    if (!S.sender || S.session !== session) return;
    try {
      const report = await S.sender.getStats();
      if (S.session !== session || !S.sender) return;
      report.forEach((r) => {
        if (r.type !== "outbound-rtp" || r.kind !== "video") return;
        if (S.prev?.id === r.id) {
          const dt = (r.timestamp - S.prev.timestamp) / 1000;
          if (dt <= 0) return;
          const source = report.get(r.mediaSourceId);
          const sent = Number.isFinite(r.framesSent) && Number.isFinite(S.prev.framesSent)
            ? (r.framesSent - S.prev.framesSent) / dt : r.framesPerSecond;
          const fps = (value) => Number.isFinite(value) && value >= 0 ? Math.round(value) : "–";
          const mbps = ((r.bytesSent - S.prev.bytesSent) * 8) / dt / 1e6;
          const reason = r.qualityLimitationReason;
          const limit = reason && reason !== "none" ? ` · limited by ${reason}` : "";
          $("stats").textContent =
            `Camera ${fps(source?.framesPerSecond)} fps · Sent ${fps(sent)} fps\n` +
            `${mbps.toFixed(1)} Mbit/s · ${r.frameWidth || "?"}×${r.frameHeight || "?"}${limit}`;
        }
        S.prev = r;
      });
    } catch (_) {}
  }, 1000);
}

$("go").addEventListener("click", () => (S.pc || S.starting ? stop(false) : start()));
$("flip").addEventListener("click", () =>
  applyCamera(() => { S.facing = S.facing === "user" ? "environment" : "user"; }));
for (const h of [720, 1080]) {
  $("r" + h).addEventListener("click", () => applyCamera(() => { S.height = h; }));
}
for (const o of ["landscape", "portrait"]) {
  $("o-" + o).addEventListener("click", () => applyCamera(() => { S.orient = o; }));
}
$("bitrate").addEventListener("change", async (e) => { S.bitrate = Number(e.target.value); await applyBitrate(); });
document.addEventListener("visibilitychange", () => {
  // The browser releases the wake lock in the background; take a new one when the page is visible again.
  if (document.visibilityState === "visible" && S.pc) acquireWake(S.session);
});
syncUi();
