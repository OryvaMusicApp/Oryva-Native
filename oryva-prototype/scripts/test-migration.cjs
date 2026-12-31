// Linux CI only: run under a private D-Bus session with an unlocked test keyring.
const { app, safeStorage, BrowserWindow } = require("electron");
const fs = require("node:fs");
const path = require("node:path");
if (!process.env.ORYVA_TEST_PROFILE || app.getPath("appData") !== process.env.ORYVA_TEST_PROFILE)
  throw Error("isolated profile required");
const profile = path.join(app.getPath("appData"), "Liner");
fs.mkdirSync(path.join(profile, "auth"), { recursive: true });
app.setPath("userData", profile);
app.setName("Lane");
app.whenReady().then(async () => {
  if (!safeStorage.isEncryptionAvailable() || safeStorage.getSelectedStorageBackend() === "basic_text")
    throw Error("test keyring unavailable");
  const data = safeStorage.encryptString(JSON.stringify({
    user: { id: "42" }, authBackend: "hyprr", accessToken: "fixture-a", refreshToken: "fixture-b",
  })).toString("base64");
  fs.writeFileSync(path.join(profile, "auth/session.json"), JSON.stringify({ encrypted: true, data }));
  const win = new BrowserWindow({ show: false });
  await win.loadFile(path.join(__dirname, "migration/empty.html"));
  await win.webContents.executeJavaScript(
    `localStorage.setItem("liner_player_session_v2", '{"state":{"volume":0.55}}')`);
  await win.webContents.session.flushStorageData();
  app.quit();
}).catch(error => { console.error(error); app.exit(1); });
