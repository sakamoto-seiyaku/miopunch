// Imported by wasm-bindgen on the page and by addModule on the audio thread.
export function pcm_module_url() { return import.meta.url; }

if (typeof AudioWorkletProcessor !== 'undefined') {
    class Playback extends AudioWorkletProcessor {
        constructor() {
            super();
            this.ring = [new Float32Array(7200), new Float32Array(7200)];
            this.reset();
            this.port.onmessage = ({data}) => {
                if (data.reset !== undefined) {
                    this.epoch = data.reset;
                    return this.reset();
                }
                const frames = data[0].length;
                if (frames > 7200 - this.size) return;
                const start = (this.head + this.size) % 7200;
                const first = Math.min(7200 - start, frames);
                for (let i = 0; i < 2; i++) {
                    const plane = data[i] ?? data[0];
                    this.ring[i].set(plane.subarray(0, first), start);
                    this.ring[i].set(plane.subarray(first), 0);
                }
                this.size += frames;
            };
        }
        reset() {
            this.size = this.head = this.consumed = 0;
            this.playing = false;
        }
        process(_, [channels]) {
            if (!channels.length) return true;
            if (!this.playing && this.size < 576) return true;
            const count = Math.min(channels[0].length, this.size);
            for (let j = 0; j < count; j++) {
                channels[0][j] = this.ring[0][this.head];
                channels[1][j] = this.ring[1][this.head];
                this.head = (this.head + 1) % 7200;
            }
            this.size -= count;
            this.playing = this.size > 0;
            this.consumed += count;
            if (this.consumed >= 960 || !this.playing) {
                this.port.postMessage({epoch: this.epoch, frames: this.consumed});
                this.consumed = 0;
            }
            return true;
        }
    }
    registerProcessor('miocube-pcm', Playback);
}
