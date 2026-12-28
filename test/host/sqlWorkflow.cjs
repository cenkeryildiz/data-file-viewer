const assert = require('node:assert/strict');
const fs = require('node:fs/promises');
const path = require('node:path');
const os = require('node:os');
const net = require('node:net');
const { spawn, execFileSync } = require('node:child_process');
const { chromium } = require('playwright');
const { xlsxFile } = require('../../out-test/test/stress/generators/_write');

// DFV_VSCODE_EXECUTABLE selects a pinned downloaded VS Code in CI. The default
// uses the local macOS application, always with disposable user/extension dirs.
(async () => {
  const executable = (await import('../vsix_smoke/helpers.mjs')).vscodeExecutable();
  const vsix = process.env.DFV_VSIX || path.resolve(`data-file-viewer-${require('../../package.json').version}.vsix`);
  const developmentPath = process.env.DFV_EXTENSION_DEVELOPMENT_PATH && path.resolve(process.env.DFV_EXTENSION_DEVELOPMENT_PATH);
  let cli = process.platform === 'darwin'
    ? path.resolve(executable.replace(/^.*hidden-code\.sh$/, '/Applications/Visual Studio Code.app/Contents/MacOS/Code'), '../../Resources/app/out/cli.js')
    : path.join(path.dirname(executable), 'resources/app/out/cli.js');
  // Recent Windows archives keep resources beneath a version directory;
  // Code.exe remains at the archive root. Support both packaged layouts.
  if (process.platform === 'win32' && !await fs.stat(cli).then(s => s.isFile(), () => false)) {
    const installRoot = path.dirname(executable);
    const candidates = [];
    for (const entry of await fs.readdir(installRoot, { withFileTypes: true })) {
      if (!entry.isDirectory()) continue;
      const candidate = path.join(installRoot, entry.name, 'resources/app/out/cli.js');
      if (await fs.stat(candidate).then(s => s.isFile(), () => false)) candidates.push(candidate);
    }
    assert.equal(candidates.length, 1, 'one Windows VS Code CLI entry point');
    cli = candidates[0];
  }
  const root = await fs.mkdtemp(path.join(process.platform === 'darwin' ? '/tmp' : os.tmpdir(), 'dfvh-'));
  let browser, child;
  const env = { ...process.env }; delete env.ELECTRON_RUN_AS_NODE;
  const stop = () => {
    if (!child?.pid) return;
    if (process.platform === 'win32') {
      try { execFileSync('taskkill', ['/pid', String(child.pid), '/t', '/f'], { stdio: 'ignore' }); } catch {}
    } else { try { process.kill(-child.pid, 'SIGKILL'); } catch {} }
  };
  const deadline = setTimeout(() => { stop(); console.error('Installed-host test exceeded its deadline.'); process.exit(1); }, 120000);
  try {
    const user = path.join(root, 'user'), extensions = path.join(root, 'extensions');
    await fs.mkdir(path.join(user, 'User'), { recursive: true });
    await fs.writeFile(path.join(user, 'User', 'settings.json'), JSON.stringify({
      'workbench.startupEditor': 'none', 'security.workspace.trust.enabled': false,
      'extensions.autoUpdate': false, 'extensions.ignoreRecommendations': true, 'update.mode': 'none',
      'workbench.editorAssociations': { '*.xlsx': 'dataFileViewer.editor' },
    }));
    const source = path.join(root, 'data.xlsx');
    await xlsxFile(source, [{ name: 'Raw_Data', rows: [
      ['Series', 'Description'], ['example', 'Synthetic'], [], [null, 'Date', 'value'],
      ...Array.from({ length: 300 }, (_, i) => [null, new Date(Date.UTC(1989, 6, 1 + i)).toISOString().slice(0, 10), i]),
    ] }]);
    const original = await fs.readFile(source);
    if (!developmentPath) execFileSync(executable, [cli, '--user-data-dir', user, '--extensions-dir', extensions, '--install-extension', vsix, '--force'],
      { env: { ...env, ELECTRON_RUN_AS_NODE: '1' }, stdio: 'pipe', timeout: 30000 });
    const server = net.createServer();
    await new Promise(resolve => server.listen(0, '127.0.0.1', resolve));
    const port = server.address().port;
    await new Promise(resolve => server.close(resolve));
    child = spawn(executable, ['--user-data-dir', user, '--extensions-dir', extensions,
      ...(developmentPath ? [`--extensionDevelopmentPath=${developmentPath}`] : []),
      `--remote-debugging-port=${port}`, '--disable-gpu', '--disable-extension', 'GitHub.copilot-chat',
      '--skip-welcome', '--skip-release-notes', '--disable-telemetry', '--new-window', source],
      { env, detached: process.platform !== 'win32', stdio: 'ignore' });
    child.on('error', error => { console.error(error.message); });
    for (let i = 0; i < 80 && !browser; i++) {
      try { browser = await chromium.connectOverCDP(`http://127.0.0.1:${port}`, { timeout: 1000 }); }
      catch { await new Promise(resolve => setTimeout(resolve, 250)); }
    }
    assert.ok(browser, 'VS Code debugging endpoint');
    let page, frame;
    for (let i = 0; i < 160 && !frame; i++) {
      page = browser.contexts()[0]?.pages().at(-1);
      if (page) for (const candidate of page.frames()) if (await candidate.locator('.sheet-table-sql').count() === 2) frame = candidate;
      if (!frame) await new Promise(resolve => setTimeout(resolve, 250));
    }
    assert.ok(frame, 'workbook editor rendered two detected tables');
    if (process.env.DFV_BACKEND !== 'reference') {
      assert.ok(process.env.DFV_TABLE_WORKER, 'native host qualification names its exact worker');
      const { descendants } = await import('../vsix_smoke/helpers.mjs');
      const worker = await fs.realpath(process.env.DFV_TABLE_WORKER);
      assert.ok(descendants(child.pid).some(p => p.command.includes(worker)), 'the native table worker is running under this VS Code instance');
    }
    console.log(`${developmentPath ? 'Unpacked development' : 'Packaged'} VS Code workbook rendered.`);
    page.setDefaultTimeout(10000);
    await page.bringToFront();
    const editor = frame.locator('.cm-content');
    // CodeMirror must receive select-all through its keymap: contenteditable
    // fill can insert before its DOM-selection observer runs.
    const typeSql = async text => {
      await editor.click();
      await page.keyboard.press(process.platform === 'darwin' ? 'Meta+A' : 'Control+A');
      await page.keyboard.insertText(text);
      assert.equal(await editor.innerText(), text, 'exact SQL before the next action');
    };
    await typeSql('SELECT 42 AS saved_draft;');
    const choices = await frame.locator('#query-target option').evaluateAll(options => options.map(o => ({ value: o.value, label: o.textContent })));
    const main = choices.find(o => o.label.includes('Table 2'));
    assert.ok(main);
    await frame.selectOption('#query-target', main.value);
    await frame.waitForFunction(() => document.querySelector('td[data-r="3"][data-c="1"]')?.style.boxShadow.includes('inset'));
    assert.equal(await frame.locator('.row-num').first().textContent(), '1');
    assert.equal(await frame.locator('#query-schema').count(), 0);
    await frame.waitForFunction(() => document.querySelector('.cm-content').textContent.includes('Table 2'));
    assert.match(await editor.innerText(), /Table 2"\s+LIMIT 100;$/);
    await frame.locator('#query-undo').click();
    assert.equal(await editor.innerText(), 'SELECT 42 AS saved_draft;');
    await frame.selectOption('#query-target', '');
    await frame.selectOption('#query-target', main.value);
    await frame.waitForFunction(() => document.querySelector('.cm-content').textContent.includes('Table 2'));
    await frame.locator('#query-undo').click();
    assert.equal(await editor.innerText(), 'SELECT 42 AS saved_draft;');
    await frame.locator('.sheet-table-sql').nth(1).click();
    await frame.waitForFunction(() => document.querySelector('.cm-content').textContent.includes('Table 2'));
    await typeSql(`SELECT * FROM "Raw_Data · Table 2" WHERE CAST("Date" AS DATE) >= DATE '1990-01-01' LIMIT 100;`);
    await frame.locator('#run-btn').click();
    await frame.waitForFunction(() => !document.querySelector('.sheet-table-sql') && document.querySelector('.results-footer')?.textContent.includes('100'));
    assert.ok((await frame.locator('body').innerText()).includes('1990-01-01'));
    assert.deepEqual(await fs.readFile(source), original);
    console.log(`${developmentPath ? 'Unpacked development' : 'Installed'}-host SQL workflow passed: worksheet outline, row numbers, draft, handoff, restore, exact date boundary, 100 rows and unchanged source.`);
  } finally {
    // Stop our VS Code process before closing its CDP connection. Keep the
    // hard deadline active through teardown, including a failed host launch.
    stop();
    await browser?.close().catch(() => undefined);
    await fs.rm(root, { recursive: true, force: true, maxRetries: 20, retryDelay: 100 });
    clearTimeout(deadline);
  }
})().catch(error => { console.error(error); process.exitCode = 1; });
