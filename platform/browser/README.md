# Self-hosted browser entry

This static delivery loads the project's real Rust/WASM node in the browser.
The small page is a technical host, not the [NSH Web product interface](../../docs/specs/client/hosts.md). It needs no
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
package hash, current input hashes and every shipped file. Packaging verifies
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
