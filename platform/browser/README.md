# MioCube in the browser

## Deploy the NSH Web workbench

Build both WASM modules from the repository root with the
`wasm32-unknown-unknown` target, Clang, llvm-ar and the repository's
`wasm-bindgen 0.2.129`. After changing the NSH manifest, refresh its
independent lockfile online before the locked, offline build:

```sh
rtk proxy python3 scripts/cargo_cache.py run -- fetch --manifest-path platform/nsh-onboarding/Cargo.toml
rtk proxy python3 scripts/build_browser_client.py --if-needed --with-web-app
```

For distribution add `--release`. The final JSON line gives the absolute
`webApp` directory under the rotating receipt. Copy **that directory's
contents** to a dedicated HTTPS origin. For a local check, run
`python3 -m http.server 8080 --bind 127.0.0.1` inside it and visit
`http://localhost:8080/`. Do not serve the receipt itself or open a file URL.

| Files | HTTP Content-Type |
| --- | --- |
| `index.html` | `text/html` |
| `manifest.webmanifest` | `application/manifest+json` |
| `nsh.js`, `miocube_ui.js`, `miocube_web_host.js`, `pkg/miocube_browser.js` and JS snippets | `text/javascript` |
| `miocube_ui_bg.wasm`, `pkg/miocube_browser_bg.wasm` | `application/wasm` |
| `release.json` | `application/json` |
| Both packages' `.d.ts` files | `text/plain` |

Check the served paths and headers against `release.json` → `mime`. Its
`version` covers the static file inventory (excluding the manifest itself).
Publish the directory as one version and require cache revalidation for
these stable names. Keep the previous directory for rollback. Set
`Content-Security-Policy: frame-ancestors 'none'` on the server.

The UI build selects `web-host` without default features and overrides
the library type to `cdylib` for this invocation only. The player from the
locked NSH checkout loads the adapted bindgen glue and starts the Rust root.
The separate `pkg/` module owns the only BrowserNetwork. Both packages must
match the pinned CLI and profile. Without `--with-web-app`, `--if-needed`
still refreshes just the SDK.

### Check the live entry

1. In a fresh profile create a network, export the recovery card, verify the
   downloaded file locally and explicitly confirm it is saved. In **网络**,
   issue an invitation. Open the same site in a second browser profile,
   join, then approve the matching device ID in the first profile.
2. Verify both **设备** lists update. A second tab in the same profile should
   report the identity in use. Close the owner and reopen: **设置** should
   show the same ID. Identity and membership live in IndexedDB; closing
   disconnects the node without removing membership.
3. Grant file access under **网络**, enable receiving under **设备**, sync
   permissions on the sender and send a file. Download the received OPFS
   copy explicitly. Repeat with the roles reversed. Receiving is off again
   after reopening. Clearing site data can lose both identity and files.

Terminal sessions and bounded TCP/UDP requests use an authorized remote
provider. The Web preview displays a single isolated response without active
content. The hidden desktop viewer canvas is reserved for the stream client.

## SDK-only technical host

The separate technical page in this directory loads the same Rust/WASM SDK.
The archive and `window.miocube` examples below apply only to this page. It needs no
native node, server-side identity, API backend or JavaScript dependency install.

Extract the generated archive into a dedicated HTTPS origin. Serve `.wasm` as
`application/wasm`, JavaScript as `text/javascript`, and the web manifest as
`application/manifest+json`. `localhost` HTTP is suitable for a local check;
ordinary non-local HTTP lacks the secure-context capabilities this entry needs.
Keep the supplied `pkg/` directory and its snippet paths together.

Node identity and saved membership are scoped to the browser profile and origin,
and remain in IndexedDB. Another tab on that origin is rejected while the first
holds the SDK's Web Lock. Closing a tab releases ownership without authoring a
membership removal; reopening can recover the saved identity and authorization.
Moving to another origin or clearing browser storage does not preserve that
state. Use the existing explicit recovery/backup operations when moving it.

After reopening the node, **File tasks** shows transfers that still have a
saved checkpoint. The sender chooses **Continue** or **Choose original file**
if the page no longer has access to the source. Choosing another file with the
same name cannot resume the task unless its contents match. The receiving page
can re-enable file receiving from the task view; reopening does not switch it
on. If the receiver may already have saved the file, **Check saved result**
can recover its receipt without reading the source again. Received prefixes
stay in OPFS; outgoing tasks retain metadata and any file handle the browser
can still read.

For a local check from the extracted directory:

```sh
python3 -m http.server 8080 --bind 127.0.0.1
```

Open `http://localhost:8080/`. The public entry is `window.miocube`:

```javascript
await miocube.ready;
const first = await miocube.open();       // existing or unadmitted node
miocube.status();                         // a copy of the current public state
await miocube.close();                    // now inactive; the SDK lease is released
const next = await miocube.open();        // same page, same saved identity
console.assert(next.id === first.id);
```

The page owns the WASM handle. **Close node** and `miocube.close()` use the
same path. Close stops accepting work, ends the page's observation and waits
for in-flight calls. Status stays active until the SDK releases its Web Lock
and the handle is freed. Concurrent closes share that work; closing an
inactive page is harmless. Await close before starting again. Old updates
and file controls cannot act on the reopened node.

`create(configuration)`, `join(configuration, invitation)` and
`joinGuest(configuration, invitation)` are alternatives to `open(configuration)`.
Omitting configuration retains SDK defaults and saved choices. Use the same
`miocube` object for actions and await their results:

- After creation, use `exportRecoveryCard(passphrase)` or, for a paper copy,
  `exportPaperRecoveryCard(true)`. Call `acknowledgeRecoverySaved()` only
  after saving the card. The page never confirms this step automatically.
- Use `invitation()`, `requestJoin(false)` or `redeemGuest()` for admission.
  Administrators can use `admissionRequests()`, `approveAdmission(applicant, request)`
  and `rejectAdmission(applicant, request)`.
- For management, use `beginManagementSession()`, `manage(session, action, target)`
  and `endManagementSession(session)`. The page also supports
  `setServiceRule(provider, service, previous, ruleJson)`,
  `setDeviceDisplayName(name)` and `enableFiles()`. The SDK checks permissions
  against the saved identity, just as on other hosts.

Configure the HTTP server to avoid caching `index.html`, `entry.js` and
`release.json` across deployments, and publish each complete version together.
Add `frame-ancestors 'none'` to the server's CSP header. The bundled CSP permits
the SDK's configurable contact resources and forbids frames and external scripts.
No service worker silently swaps the SDK while a node is active.

`release.json` identifies the verified WASM build receipt or stamp, source
package hash, input hashes and every shipped file. Read `source_current` with
`source_verification`: `workspace-stamp` compares the current workspace inputs
with the incremental build stamp; `frozen-inputs` verifies the original frozen
input manifest (including `Cargo.lock`) and the selected repository dependencies
again before publication. A frozen input mismatch requires a new build receipt.
The selected dependency list alone does not establish freshness. Packaging verifies
and reuses those SDK outputs; it invokes neither Cargo nor wasm-bindgen, and
excludes the development-only `BrowserNode` probe (`probe-demo` feature).

To build and package the self-hosted browser archive from source:

```sh
rtk proxy python3 scripts/build_browser_client.py --release --if-needed
rtk proxy python3 scripts/package_browser_host.py --release
```

For frozen-pin delivery builds produced with `scripts/build_browser_client.py --inputs ...`,
pass the generated build receipt directly:

```sh
rtk proxy python3 scripts/package_browser_host.py --wasm-receipt .artifacts/runs/<build>/build.json
```

The generated archive (`package.tar.gz` and pinned `miocube-browser.tar.gz` under
`.artifacts/runs/`) contains `index.html`, `entry.js`, `manifest.webmanifest`,
`release.json`, and `pkg/` (including `./pkg/compiled.js` and `./pkg/compiled.d.ts`).
The standalone relay probe page (`browser-probe/index.html`) is not part of this
delivery and requires an explicit `--probe-demo` development build.

The web manifest supplies a standalone entry, but browser installation and a
particular public deployment address require their own acceptance. Publishing
this bundle does not authorize overwriting the historical demo or an existing
origin's stored node.
