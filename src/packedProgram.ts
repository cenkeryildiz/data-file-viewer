import { chmodSync, existsSync, readFileSync, renameSync, rmSync, writeFileSync } from 'node:fs';
import { brotliDecompressSync } from 'node:zlib';

/**
 * The bundled program at `path`. The package holds it as `path.br`, a third smaller than the archive packs it;
 * the first use after an install unpacks it beside that file, once.
 * shortcut: needs a writable extension folder, unpack into global storage if a read-only install turns up.
 */
export function packedProgram(path: string): string {
  if (existsSync(path)) return path;
  const packed = `${path}.br`, part = `${path}.${process.pid}.part`;
  try {
    writeFileSync(part, brotliDecompressSync(readFileSync(packed)));
    chmodSync(part, 0o755);
    renameSync(part, path); // whole or not at all: another window may be starting it
    rmSync(packed, { force: true });
  } catch (error) {
    rmSync(part, { force: true });
    // Another window unpacked it meanwhile, or this build has no such program (the caller reports that).
    if (!existsSync(path) && existsSync(packed)) throw error;
  }
  return path;
}
