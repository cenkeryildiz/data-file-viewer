import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { copyFileSync, mkdtempSync, rmSync, statSync } from 'node:fs';
import { tmpdir } from 'node:os';
import path from 'node:path';
import { vsixManifest } from './helpers.mjs';

const [candidate, ...extra] = process.argv.slice(2);
assert.ok(candidate && !extra.length && path.extname(candidate) === '.vsix',
  'Usage: npm run test:release -- /path/to/candidate.vsix');
assert.ok(statSync(candidate).isFile(), 'Pass a regular VSIX file');

const scratch = mkdtempSync(path.join(tmpdir(), 'dfv-release-'));
try {
  const vsix = path.join(scratch, path.basename(candidate));
  copyFileSync(candidate, vsix);
  const { name, version } = vsixManifest(vsix);
  console.log(`Release checks for ${name} ${version} (${candidate})`);

  const suites = [
    ['Table readback, large results, live refresh and worker recovery', 'test/vsix_smoke/phase1.mjs', ['--only', '^(B4 |W |G1 |K |Live |DR-|no staging)']],
    ['PDF backup and reopen', 'test/vsix_smoke/pdf_backup_reopen.mjs', [vsix]],
    ['PDF geometry', 'test/vsix_smoke/pdf_geometry.mjs', [vsix]],
    ['PDF forms', 'test/vsix_smoke/pdf_forms_bulk.mjs', [vsix]],
    ['PDF tags and redaction', 'test/vsix_smoke/pdf_tags_redact.mjs', [vsix]],
  ];
  const env = { ...process.env, DFV_VSIX: vsix };
  const failed = [];
  function run(label, args) {
    console.log(`\n${label}`);
    const start = Date.now();
    const result = spawnSync(process.execPath, args, { env, stdio: 'inherit' });
    if (result.error) console.error(result.error.message);
    const passed = result.status === 0;
    console.log(`${passed ? 'PASS' : 'FAIL'} ${label} (${((Date.now() - start) / 1000).toFixed(1)} s)`);
    if (!passed) failed.push(label);
    return passed;
  }

  if (run('Build native host test helpers', ['node_modules/typescript/bin/tsc', '-p', 'tsconfig.test.json'])) {
    for (const test of ['nativeHostRefusals', 'nativeHostRange', 'nativeHostPlot', 'nativeHostLifecycle', 'ex07Host', 'pdfUiHost']) {
      run(test, [`test/host/${test}.cjs`]);
    }
  }
  for (const [label, script, args] of suites) run(label, [script, ...args]);
  if (failed.length) {
    console.error(`Failed release checks: ${failed.join(', ')}`);
    process.exitCode = 1;
  }
} finally {
  rmSync(scratch, { recursive: true, force: true });
}
