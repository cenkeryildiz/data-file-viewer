// Stops VS Code at its first line, makes every window it will open transparent and unable to take the focus, then lets it run.
// Transparent, not hidden: macOS stops drawing a hidden or covered window, and the tests' clicks would wait for ever.
const [port, pid] = process.argv.slice(2), sleep = ms => new Promise(r => setTimeout(r, ms));
const alive = () => { try { process.kill(+pid, 0); return true; } catch { return false; } };
let target;
for (const end = Date.now() + 20000; !target && Date.now() < end && alive(); await sleep(50)) target = await fetch(`http://127.0.0.1:${port}/json`).then(r => r.json()).then(l => l[0], () => null);
if (!target) { console.log('no inspector'); process.exit(1); }
const ws = new WebSocket(target.webSocketDebuggerUrl); await new Promise((ok, no) => { ws.onopen = ok; ws.onerror = no; });
let id = 0; const wait = new Map(); let paused; const atStart = new Promise(r => { paused = r; });
ws.onmessage = m => { const d = JSON.parse(m.data); if (d.id) { wait.get(d.id)?.(d); wait.delete(d.id); } else if (d.method === 'Debugger.paused') paused(); };
const send = (method, params = {}) => new Promise(r => { wait.set(++id, r); ws.send(JSON.stringify({ id, method, params })); });
const patch = () => {
  const { app, BrowserWindow } = process.getBuiltinModule('module').createRequire(process.execPath)('electron');
  const quiet = () => { app.setActivationPolicy?.('accessory'); app.dock?.hide(); };
  quiet(); app.whenReady().then(quiet); app.focus = () => {};
  const P = BrowserWindow.prototype, inactive = P.showInactive;
  P.show = function () { this.setOpacity(0); inactive.call(this); };
  P.focus = function () { this.webContents.focus(); }; P.moveTop = () => {};
  app.on('browser-window-created', (_, w) => { 
    w.setOpacity(0); w.setIgnoreMouseEvents(true); w.setOpacity = () => {};
    // Above everything and on every desktop, so that no window ever covers it.
    w.setAlwaysOnTop(true, 'screen-saver'); w.setVisibleOnAllWorkspaces(true, { visibleOnFullScreen: true, skipTransformProcessType: true }); w.setAlwaysOnTop = () => {};
  });
  return 'hidden';
};
await send('Runtime.enable'); await send('Debugger.enable'); await send('Runtime.runIfWaitingForDebugger'); await Promise.race([atStart, sleep(10000)]);
const r = await send('Runtime.evaluate', { expression: `(${patch})()`, includeCommandLineAPI: true, returnByValue: true });
console.log(new Date().toISOString(), JSON.stringify(r.result?.exceptionDetails?.exception?.description ?? r.result?.result?.value));
await send('Debugger.disable'); await send('Debugger.resume'); ws.close(); process.exit(0);
