package studio.conspect.cast.tv.iso

import android.media.MediaCodec
import android.media.MediaCodecInfo
import android.media.MediaFormat
import android.os.SystemClock
import studio.conspect.cast.tv.iso.camera.IsoReason
import studio.conspect.cast.tv.iso.camera.LocalMicSource
import java.nio.ByteOrder

/** Guarded virtual mic only. Encode ordered branch to discarded AAC in memory, never a file. */
internal fun verifySharedMic(mic: LocalMicSource, isoFirst: Boolean, singleMic: () -> Unit): String {
    val codec = MediaCodec.createEncoderByType(MediaFormat.MIMETYPE_AUDIO_AAC)
    val samples = ShortArray(960)
    val deadline = SystemClock.elapsedRealtime() + 20_000
    val info = MediaCodec.BufferInfo()
    var end = 0L
    var live = 0L
    var lastLive = 0L
    var packets = 0
    var lastPts = Long.MIN_VALUE
    fun checkTime() = check(SystemClock.elapsedRealtime() < deadline)
    fun drain(eos: Boolean) {
        while (true) {
            checkTime()
            val index = codec.dequeueOutputBuffer(info, if (eos) 5000 else 0)
            if (index == MediaCodec.INFO_TRY_AGAIN_LATER && !eos) return
            if (index < 0) continue
            try {
                if (info.size > 0 && info.flags and MediaCodec.BUFFER_FLAG_CODEC_CONFIG == 0) {
                    check(info.presentationTimeUs > lastPts)
                    lastPts = info.presentationTimeUs
                    packets++
                }
                if (info.flags and MediaCodec.BUFFER_FLAG_END_OF_STREAM != 0) {
                    check(eos)
                    return
                }
            } finally { codec.releaseOutputBuffer(index, false) }
        }
    }
    fun input(): Int {
        while (true) {
            drain(false)
            val index = codec.dequeueInputBuffer(5000)
            if (index >= 0) return index
        }
    }
    fun feed() {
        checkTime()
        check(mic.isoAllowed())
        val chunk = mic.pollIso(samples)
        if (chunk == null) {
            SystemClock.sleep(4)
            return
        }
        check(chunk.first == end)
        val index = input()
        checkNotNull(codec.getInputBuffer(index)).order(ByteOrder.nativeOrder()).asShortBuffer().put(samples, 0, chunk.count)
        samples.fill(0)
        check(mic.isoAllowed())
        codec.queueInputBuffer(index, 0, chunk.count * 2, end * 1_000_000 / 48_000, 0)
        end += chunk.count
    }
    fun readLive() {
        checkTime()
        check(mic.allowed())
        val chunk = mic.poll(samples) ?: return
        samples.fill(0)
        check(chunk.first >= lastLive)
        lastLive = chunk.first + chunk.count
        live += chunk.count
    }
    try {
        val format = MediaFormat.createAudioFormat(MediaFormat.MIMETYPE_AUDIO_AAC, 48000, 1).apply {
            setInteger(MediaFormat.KEY_AAC_PROFILE, MediaCodecInfo.CodecProfileLevel.AACObjectLC)
            setInteger(MediaFormat.KEY_BIT_RATE, 128000)
        }
        codec.configure(format, null, null, MediaCodec.CONFIGURE_FLAG_ENCODE)
        codec.start()
        while (end < 48_000 || live < 24_000 || packets < 20) {
            feed()
            readLive()
        }
        singleMic()
        val before = packets
        if (!isoFirst) {
            mic.stopLive()
            val boundary = maxOf(end, lastLive)
            while (end < boundary + 48_000) {
                check(!mic.allowed() && mic.poll(samples) == null)
                feed()
            }
            singleMic()
        }
        mic.stopIso()
        check(mic.isoReason == IsoReason.STOPPED && mic.pollIso(samples) == null)
        codec.queueInputBuffer(input(), 0, 0, end * 1_000_000 / 48_000, MediaCodec.BUFFER_FLAG_END_OF_STREAM)
        drain(true)
        check(packets * 1024L >= end)
        if (isoFirst) {
            val boundary = live
            while (live < boundary + 48_000) {
                check(!mic.isoAllowed() && mic.pollIso(samples) == null)
                readLive()
                SystemClock.sleep(4)
            }
            singleMic()
            mic.stopLive()
        } else check(packets >= before + 40)
        return "$end,$live,$before,$packets"
    } finally {
        samples.fill(0)
        codec.release()
    }
}
