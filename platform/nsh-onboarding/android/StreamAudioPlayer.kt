package org.miocube.onboarding

import android.content.Context
import android.media.AudioAttributes
import android.media.AudioDeviceCallback
import android.media.AudioDeviceInfo
import android.media.AudioFocusRequest
import android.media.AudioFormat
import android.media.AudioManager
import android.media.AudioTrack
import android.media.MediaCodec
import android.media.MediaFormat
import android.os.Handler
import android.os.Looper
import java.nio.ByteBuffer
import java.nio.ByteOrder
import java.util.concurrent.atomic.AtomicInteger

/** Audio has its own bounded JNI mailbox. Only this worker touches the codec and AudioTrack. */
internal class StreamAudioPlayer(
    context: Context,
    private val poll: (ByteBuffer, LongArray) -> Int,
    private val subscribe: (Boolean) -> Unit,
    private val wake: () -> Unit,
    private val unavailable: () -> Unit
) {
    private val manager = context.getSystemService(Context.AUDIO_SERVICE) as AudioManager
    private val main = Handler(Looper.getMainLooper())
    private val attributes = AudioAttributes.Builder().setUsage(AudioAttributes.USAGE_MEDIA)
        .setContentType(AudioAttributes.CONTENT_TYPE_MUSIC).build()
    private var wanted = false
    private var focused = false
    private var requested = false
    @Volatile private var enabled = false
    @Volatile private var closed = false
    @Volatile var volume = 1f
    private val generation = AtomicInteger()
    private val devices = object : AudioDeviceCallback() {
        override fun onAudioDevicesAdded(added: Array<out AudioDeviceInfo>) { generation.incrementAndGet(); wake() }
        override fun onAudioDevicesRemoved(removed: Array<out AudioDeviceInfo>) { generation.incrementAndGet(); wake() }
    }
    private val focus = AudioFocusRequest.Builder(AudioManager.AUDIOFOCUS_GAIN)
        .setAudioAttributes(attributes)
        .setOnAudioFocusChangeListener({ change ->
            if (wanted && !closed) {
                focused = change == AudioManager.AUDIOFOCUS_GAIN
                if (change == AudioManager.AUDIOFOCUS_LOSS) requested = false
                update()
            }
        }, main).build()

    fun start() {
        manager.registerAudioDeviceCallback(devices, main)
        Thread(::play, "miocube-stream-audio").start()
    }

    fun listen(on: Boolean) {
        wanted = on && !closed
        if (wanted && !requested) {
            focused = runCatching { manager.requestAudioFocus(focus) }.getOrNull() ==
                AudioManager.AUDIOFOCUS_REQUEST_GRANTED
            requested = focused
        } else if (!wanted && requested) {
            manager.abandonAudioFocusRequest(focus)
            requested = false
            focused = false
        }
        update()
    }

    private var subscription = true // The negotiated Opus offer starts subscribed.
    private fun update() {
        val active = wanted && focused
        if (enabled != active) generation.incrementAndGet()
        enabled = active
        if (subscription != active) {
            subscription = active
            subscribe(active)
        }
    }

    fun close() {
        if (closed) return
        closed = true
        listen(false)
        wake()
        manager.unregisterAudioDeviceCallback(devices)
    }

    private var decoder: MediaCodec? = null
    private var track: AudioTrack? = null
    private val info = MediaCodec.BufferInfo()

    private fun open() {
        val format = MediaFormat.createAudioFormat(MediaFormat.MIMETYPE_AUDIO_OPUS, 48000, 2)
        val head = ByteBuffer.allocate(19).order(ByteOrder.LITTLE_ENDIAN).apply {
            put("OpusHead".toByteArray(Charsets.US_ASCII))
            put(1.toByte())
            put(2.toByte())
            putShort(0)
            putInt(48000)
            putShort(0)
            put(0.toByte())
            flip()
        }
        fun time(ns: Long) = ByteBuffer.allocate(8).order(ByteOrder.nativeOrder()).apply {
            putLong(ns)
            flip()
        }
        format.setByteBuffer("csd-0", head)
        format.setByteBuffer("csd-1", time(0))
        format.setByteBuffer("csd-2", time(80_000_000))
        format.setInteger(MediaFormat.KEY_PCM_ENCODING, AudioFormat.ENCODING_PCM_16BIT)
        val codec = MediaCodec.createDecoderByType(MediaFormat.MIMETYPE_AUDIO_OPUS)
        decoder = codec
        codec.configure(format, null, null, 0)
        codec.start()
        val pcm = AudioFormat.Builder().setSampleRate(48000).setChannelMask(AudioFormat.CHANNEL_OUT_STEREO)
            .setEncoding(AudioFormat.ENCODING_PCM_16BIT).build()
        val minimum = AudioTrack.getMinBufferSize(48000, pcm.channelMask, pcm.encoding)
        track = AudioTrack.Builder().setAudioAttributes(attributes).setAudioFormat(pcm)
            .setTransferMode(AudioTrack.MODE_STREAM).setBufferSizeInBytes(maxOf(minimum, 2 * 960 * 4))
            .setPerformanceMode(AudioTrack.PERFORMANCE_MODE_LOW_LATENCY).build()
        track?.setVolume(volume)
        track?.play()
    }

    private fun reset() {
        runCatching { track?.pause() }
        runCatching { track?.flush() }
        runCatching { track?.release() }
        runCatching { decoder?.release() }
        track = null
        decoder = null
    }

    private fun play() {
        val bytes = ByteBuffer.allocateDirect(4096)
        val meta = LongArray(8)
        var epoch = 0L
        var current = generation.get()
        try {
            while (!closed) {
                bytes.clear()
                val event = poll(bytes, meta)
                if (closed || event == 5 || event == 6) return
                val next = generation.get()
                if (next != current || event == 4 || (event == 3 && (meta[0] != epoch || meta[3] and 2L != 0L))) {
                    reset()
                    epoch = meta[0]
                    val stale = current != next
                    current = next
                    if (stale) continue
                }
                if (!enabled) continue
                if (event == 3 && meta[3] and 1L == 0L && meta[7] in 1L..4096L) {
                    if (decoder == null) open()
                    val codec = checkNotNull(decoder)
                    val index = codec.dequeueInputBuffer(2000)
                    if (index >= 0) {
                        bytes.limit(meta[7].toInt())
                        checkNotNull(codec.getInputBuffer(index)).put(bytes)
                        codec.queueInputBuffer(index, 0, bytes.limit(), meta[2], 0)
                    }
                }
                val codec = decoder ?: continue
                val output = track ?: continue
                output.setVolume(volume.coerceIn(0f, 1f))
                while (enabled && !closed && current == generation.get()) {
                    val index = codec.dequeueOutputBuffer(info, 4_000)
                    if (index == MediaCodec.INFO_OUTPUT_FORMAT_CHANGED) continue
                    if (index < 0) break
                    try {
                        val pcm = codec.getOutputBuffer(index) ?: continue
                        if (info.size > 0) {
                            pcm.position(info.offset)
                            pcm.limit(info.offset + info.size)
                            while (pcm.hasRemaining() && enabled && !closed && current == generation.get()) {
                                val written = output.write(pcm, pcm.remaining(), AudioTrack.WRITE_BLOCKING)
                                if (written == AudioTrack.ERROR_DEAD_OBJECT) {
                                    generation.incrementAndGet()
                                    break
                                }
                                check(written > 0)
                            }
                        }
                    } finally {
                        codec.releaseOutputBuffer(index, false)
                    }
                }
            }
        } catch (_: Exception) {
            main.post { if (!closed) { close(); unavailable() } }
        } finally {
            reset()
        }
    }
}
