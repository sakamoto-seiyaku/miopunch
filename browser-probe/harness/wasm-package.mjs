import { execFileSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { readFileSync } from 'node:fs';
import { join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const root = fileURLToPath(new URL('../../', import.meta.url));
const defaultPkg = resolve(root, 'browser-probe/pkg');
const js = 'miopunch_browser_probe.js';
const wasm = 'miopunch_browser_probe_bg.wasm';

// The repo build checks source/tool freshness and the WASM hash. Frozen
// packages can use a separate build receipt, or carry a stamp for byte checks.
export function checkWasmPackage(pkgDir, { probeDemo = false } = {}) {
  const pkg = resolve(pkgDir);
  const repoPackage = pkg === defaultPkg;
  const stampPath = join(pkg, '.stamp.json');
  try {
    if (repoPackage) {
      const args = ['-B', join(root, 'scripts/build_browser_client.py'), '--check-stamp'];
      if (probeDemo) args.push('--probe-demo');
      execFileSync('python3', args, {
        cwd: root, encoding: 'utf8', stdio: ['ignore', 'pipe', 'pipe'],
      });
    }

    let recorded;
    try {
      recorded = readFileSync(stampPath, 'utf8');
    } catch (error) {
      if (!repoPackage && error.code === 'ENOENT') return;
      throw error;
    }
    const stamp = JSON.parse(recorded);
    const files = [[js, 'jsSha256']];
    if (!repoPackage) files.push([wasm, 'wasmSha256']);
    for (const [file, field] of files) {
      const actual = createHash('sha256').update(readFileSync(join(pkg, file))).digest('hex');
      if (stamp?.[field] !== actual) {
        throw new Error(`${file} checksum differs from .stamp.json (${field})`);
      }
    }
    return js;
  } catch (error) {
    const reason = error.stdout?.trim() || error.stderr?.trim() || error.message;
    const remedy = repoPackage
      ? ` Refresh it with scripts/build_browser_client.py${probeDemo ? ' --probe-demo' : ''} --if-needed.`
      : '';
    throw new Error(`WASM package stamp check failed for ${pkg}: ${reason}.${remedy}`, { cause: error });
  }
}
