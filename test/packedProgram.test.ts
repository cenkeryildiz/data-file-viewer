import test from 'node:test';
import assert from 'node:assert/strict';
import { chmodSync, existsSync, mkdtempSync, readdirSync, readFileSync, rmSync, statSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { brotliCompressSync } from 'node:zlib';
import { packedProgram } from '../src/packedProgram';

test('a packed program is unpacked once, runnable, and a broken or unwritable one leaves nothing behind', () => {
  const dir = mkdtempSync(join(tmpdir(), 'dfv-packed-'));
  try {
    const program = join(dir, 'tool');
    assert.equal(packedProgram(program), program, 'a missing program is left for the caller to report');
    writeFileSync(`${program}.br`, brotliCompressSync(Buffer.from('#!/bin/sh\n')));
    chmodSync(dir, 0o500);
    assert.throws(() => packedProgram(program), /EACCES/);
    chmodSync(dir, 0o700);
    assert.equal(packedProgram(program), program);
    assert.equal(readFileSync(program, 'utf8'), '#!/bin/sh\n');
    assert.equal(statSync(program).mode & 0o777, 0o755);
    assert.deepEqual(readdirSync(dir), ['tool']);
    assert.equal(packedProgram(program), program);
    const broken = join(dir, 'broken');
    writeFileSync(`${broken}.br`, 'not brotli');
    assert.throws(() => packedProgram(broken));
    assert.ok(!existsSync(broken));
    assert.deepEqual(readdirSync(dir).sort(), ['broken.br', 'tool']);
  } finally { chmodSync(dir, 0o700); rmSync(dir, { recursive: true, force: true }); }
});
