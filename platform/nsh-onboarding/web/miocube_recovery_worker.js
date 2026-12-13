import init, { BrowserNetwork } from './pkg/miocube_browser.js';

self.onmessage = async ({ data }) => {
  self.onmessage = null;
  try {
    await init();
    const result = data.seed
      ? BrowserNetwork.encrypt_recovery_material(data.seed, data.genesis, data.passphrase)
      : BrowserNetwork.inspect_recovery_card(data.text, data.passphrase);
    self.postMessage(result);
  } catch {
    self.postMessage(null);
  } finally {
    data.seed?.fill(0);
    data.passphrase = data.text = undefined;
    self.close();
  }
};
