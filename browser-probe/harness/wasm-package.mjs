import { execFileSync } from 'node:child_process';
import { lstatSync } from 'node:fs';
import { join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const root = fileURLToPath(new URL('../../', import.meta.url));
const defaultPkg = resolve(root, 'browser-probe/pkg');

// Unstamped external packages use a separate frozen build receipt.
export function checkWasmPackage(pkgDir, { probeDemo = false } = {}) {
  const pkg = resolve(pkgDir);
  const repoPackage = pkg === defaultPkg;
  try {
    if (!repoPackage && !lstatSync(join(pkg, '.stamp.json'), { throwIfNoEntry: false })) return;
    const args = ['-B', join(root, 'scripts/build_browser_client.py'), '--check-stamp', '--pkg', pkg];
    if (probeDemo) args.push('--probe-demo');
    execFileSync('python3', args, {
      cwd: root, encoding: 'utf8', stdio: ['ignore', 'pipe', 'pipe'],
    });
    return 'miocube_browser.js';
  } catch (error) {
    const reason = error.stdout?.trim() || error.stderr?.trim() || error.message;
    const remedy = repoPackage
      ? ` Refresh it with scripts/build_browser_client.py${probeDemo ? ' --probe-demo' : ''} --if-needed.`
      : '';
    throw new Error(`WASM package stamp check failed for ${pkg}: ${reason}.${remedy}`, { cause: error });
  }
}
