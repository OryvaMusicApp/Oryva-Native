// Installed only with the stable upgrade. Never load the previous renderer.
const { app, BrowserWindow, safeStorage } = require("electron");
const fs = require("node:fs");
const path = require("node:path");

const fail = () => app.exit(1);
process.on("uncaughtException", fail);
setTimeout(fail, 30000);
if (process.stdin.isTTY || process.stdout.isTTY ||
    fs.readFileSync(0, "utf8") !== "Oryva 1.8.21\n") fail();

const root = app.getPath("appData");
const lane = path.join(root, "Lane");
const profile = fs.existsSync(lane) ? lane : path.join(root, "Liner");
const auth = path.join(profile, "auth");
const file = path.join(auth, "session.json");
let namespace = "Oryva";
if (process.platform === "linux") {
  namespace = "Lane";
  try {
    if (fs.readFileSync(path.join(auth, "credential-namespace"), "utf8").trim() === "Oryva")
      namespace = "Oryva";
  } catch (e) {
    if (e.code !== "ENOENT") throw e;
  }
  if (process.argv.includes("--alternate-namespace"))
    namespace = namespace === "Lane" ? "Oryva" : "Lane";
}
app.setName(namespace);
if (fs.existsSync(profile)) app.setPath("userData", profile);
app.disableHardwareAcceleration();
app.whenReady().then(async () => {
  let envelope;
  try {
    envelope = JSON.parse(fs.readFileSync(file, "utf8"));
  } catch (e) {
    if (e.code === "ENOENT") return app.exit(0);
    throw e;
  }
  if (!app.requestSingleInstanceLock() || envelope.encrypted !== true ||
      !safeStorage.isEncryptionAvailable() ||
      (process.platform === "linux" && safeStorage.getSelectedStorageBackend() === "basic_text"))
    return fail();
  let session;
  try {
    session = JSON.parse(safeStorage.decryptString(Buffer.from(envelope.data, "base64")));
  } catch {
    return app.exit(2);
  }
  const { authBackend: backend = "liner", accessToken, refreshToken,
          accessTokenExpiresAt, expiresAt, user } = session;
  if (!["liner", "hyprr"].includes(backend) ||
      ![accessToken, refreshToken].every(value => typeof value === "string" && value.length))
    return fail();
  let player = "";
  const owner = user?.id ? `${backend}:${user.id}` : "";
  if (owner && fs.existsSync(path.join(profile, "Local Storage"))) {
    const win = new BrowserWindow({ show: false, webPreferences: {
      sandbox: true, contextIsolation: true, nodeIntegration: false,
    } });
    await win.loadFile("empty.html");
    player = await win.webContents.executeJavaScript(
      'localStorage.getItem("liner_player_session_v2") || ""');
  }
  const tokens = { accessToken, refreshToken, accessTokenExpiresAt, expiresAt };
  process.stdout.write(JSON.stringify({ backend, tokens, legacy_player: [owner, player] }),
    () => app.exit(0));
}).catch(fail);
