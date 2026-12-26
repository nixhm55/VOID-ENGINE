using System.Buffers.Binary;
using System.Text;
using Cavern;
using Cavern.Format;
using Cavern.Format.Renderers;

namespace CavernSidecar;

internal enum RenderMode : byte
{
    Binaural = 0,
    Speaker = 1,
    Stereo = 2,
}

internal enum CommandType : byte
{
    OpenPath = 0x01,
    OpenChunkStart = 0x02,
    OpenChunkData = 0x03,
    OpenChunkEnd = 0x04,
    Seek = 0x05,
    SetMode = 0x06,
    ReadFrames = 0x07,
    Stop = 0x08,
    Ping = 0x09,
    Shutdown = 0x0A,
}

internal enum ResponseType : byte
{
    Metadata = 0x81,
    Pcm = 0x82,
    Eof = 0x83,
    Error = 0x84,
    Pong = 0x85,
    Ok = 0x86,
}

internal sealed class DecoderSession : IDisposable
{
    private const int DefaultSampleRate = 48000;
    private const int UpdateRate = 1024;

    private AudioReader? _reader;
    private Renderer? _renderer;
    private Listener? _listener;
    private Stream? _ownedStream;
    private string? _tempChunkPath;

    private RenderMode _mode = RenderMode.Binaural;
    private float _lfeGain = 1.0f;
    private float _dialnormGain = 1.0f;

    private long _samplesRendered;
    private long _totalSamples;
    private int _sampleRate = DefaultSampleRate;

    // Pre-allocated reusable output buffers to keep GC pressure near zero.
    private float[] _stereoScratch = new float[UpdateRate * 2];
    private byte[] _pcmWireScratch = new byte[UpdateRate * 2 * sizeof(float)];

    public void SetMode(RenderMode mode, float lfeGain, float dialnormGain)
    {
        _mode = mode;
        _lfeGain = Math.Clamp(lfeGain, 0.0f, 4.0f);
        _dialnormGain = Math.Clamp(dialnormGain, 0.05f, 4.0f);
        if (_listener is not null && _renderer is not null)
        {
            ConfigureListener(_listener, _renderer);
        }
    }

    public (int SampleRate, ushort Channels, bool HasObjects, ushort ObjectCount, long TotalSamples) OpenPath(string path)
    {
        Close();
        if (!File.Exists(path))
        {
            throw new FileNotFoundException($"Audio file not found: {path}", path);
        }

        var (reader, ownedStream) = OpenReaderForPath(path);
        return InitializeReader(reader, ownedStream: ownedStream, tempPath: null);
    }

    private static (AudioReader Reader, Stream? OwnedStream) OpenReaderForPath(string path)
    {
        string ext = Path.GetExtension(path);
        bool isRawTrueHdExt = ext.Equals(".thd", StringComparison.OrdinalIgnoreCase)
            || ext.Equals(".mlp", StringComparison.OrdinalIgnoreCase);

        if (isRawTrueHdExt || FileStartsWithTrueHdSync(path))
        {
            var fs = new FileStream(
                path,
                FileMode.Open,
                FileAccess.Read,
                FileShare.Read,
                bufferSize: 64 * 1024,
                FileOptions.SequentialScan);
            try
            {
                return (new MeridianLosslessPackingReader(fs), fs);
            }
            catch
            {
                fs.Dispose();
                throw;
            }
        }

        return (AudioReader.Open(path), null);
    }

    private static AudioReader OpenReaderForStream(Stream stream)
    {
        if (StreamStartsWithTrueHdSync(stream))
        {
            return new MeridianLosslessPackingReader(stream);
        }
        return AudioReader.Open(stream);
    }

    private static bool FileStartsWithTrueHdSync(string path)
    {
        try
        {
            using var fs = new FileStream(path, FileMode.Open, FileAccess.Read, FileShare.Read);
            return StreamStartsWithTrueHdSync(fs);
        }
        catch
        {
            return false;
        }
    }

    private static bool StreamStartsWithTrueHdSync(Stream stream)
    {
        if (!stream.CanSeek)
        {
            return false;
        }
        long savedPos = stream.Position;
        try
        {
            Span<byte> head = stackalloc byte[12];
            int n = stream.Read(head);
            return n >= 8 && IsTrueHdOrMlpSync(head);
        }
        finally
        {
            stream.Position = savedPos;
        }
    }

    private static bool IsTrueHdOrMlpSync(ReadOnlySpan<byte> data)
    {
        // Major syncword at offset 4: 0xF8 0x72 0x6F 0xBA (TrueHD / FBA) or 0xBB (MLP / FBB)
        return data.Length >= 8
            && data[4] == 0xF8
            && data[5] == 0x72
            && data[6] == 0x6F
            && (data[7] == 0xBA || data[7] == 0xBB);
    }

    public void BeginChunkedInput(long expectedBytes)
    {
        Close();
        // Use a temporary file in OS temp dir for chunked streaming so large
        // Atmos tracks never sit fully resident in C# managed heap RAM.
        _tempChunkPath = Path.Combine(Path.GetTempPath(), $"void-cavern-{Guid.NewGuid():N}.bin");
        _ownedStream = new FileStream(
            _tempChunkPath,
            FileMode.Create,
            FileAccess.ReadWrite,
            FileShare.None,
            bufferSize: 64 * 1024,
            FileOptions.SequentialScan);
        if (expectedBytes > 0 && expectedBytes <= 2L * 1024 * 1024 * 1024)
        {
            _ownedStream.SetLength(expectedBytes);
            _ownedStream.Position = 0;
        }
    }

    public void AppendChunk(ReadOnlySpan<byte> data)
    {
        if (_ownedStream is null)
        {
            throw new InvalidOperationException("No active chunked stream; send OPEN_CHUNK_START first.");
        }
        _ownedStream.Write(data);
    }

    public (int SampleRate, ushort Channels, bool HasObjects, ushort ObjectCount, long TotalSamples) FinishChunkedInput()
    {
        if (_ownedStream is null)
        {
            throw new InvalidOperationException("No active chunked stream to finalize.");
        }
        _ownedStream.Flush();
        _ownedStream.Position = 0;

        var stream = _ownedStream;
        var tempPath = _tempChunkPath;
        _ownedStream = null;
        _tempChunkPath = null;

        try
        {
            var reader = OpenReaderForStream(stream);
            return InitializeReader(reader, ownedStream: stream, tempPath: tempPath);
        }
        catch
        {
            stream.Dispose();
            TryDeleteFile(tempPath);
            throw;
        }
    }

    private (int SampleRate, ushort Channels, bool HasObjects, ushort ObjectCount, long TotalSamples) InitializeReader(
        AudioReader reader,
        Stream? ownedStream,
        string? tempPath)
    {
        try
        {
            reader.ReadHeader();
            var renderer = reader.GetRenderer();

            // Some containerized MP4/M4A (E-AC-3) or Matroska (TrueHD/E-AC-3) streams
            // opened via AudioTrackReader leave renderer.Objects empty. Extract verified
            // elementary stream frames into EnhancedAC3Reader or MeridianLosslessPackingReader.
            if ((renderer.Objects is null || renderer.Objects.Count == 0) && reader is AudioTrackReader trackReader)
            {
                string? sourcePath = reader.Path;
                var esTemp = Path.Combine(Path.GetTempPath(), $"void-cavern-es-{Guid.NewGuid():N}.bin");
                var esStream = new FileStream(
                    esTemp,
                    FileMode.Create,
                    FileAccess.ReadWrite,
                    FileShare.None,
                    bufferSize: 64 * 1024,
                    FileOptions.SequentialScan);
                bool extractedTrueHd = false;
                try
                {
                    var container = trackReader.Source;
                    var track = container?.GetMainAudioTrack();
                    if (container is not null && track is not null)
                    {
                        try { container.Seek(0); } catch { /* ignore */ }
                        while (track.IsNextBlockAvailable())
                        {
                            byte[] block = track.ReadNextBlock();
                            if (block is not { Length: >= 8 }) continue;
                            if (block[0] == 0x0B && block[1] == 0x77)
                            {
                                esStream.Write(block, 0, block.Length);
                            }
                            else if (IsTrueHdOrMlpSync(block) || extractedTrueHd)
                            {
                                extractedTrueHd = true;
                                esStream.Write(block, 0, block.Length);
                            }
                        }
                    }

                    // Fallback: scan MP4 mdat box(es) strictly for validated E-AC-3 syncframes (0x0B 0x77).
                    if (esStream.Length == 0)
                    {
                        if (ownedStream is not null && ownedStream.CanSeek)
                        {
                            ownedStream.Position = 0;
                            ExtractValidatedEc3FromMp4(ownedStream, esStream);
                        }
                        else if (!string.IsNullOrEmpty(sourcePath) && File.Exists(sourcePath))
                        {
                            using var srcFs = new FileStream(
                                sourcePath,
                                FileMode.Open,
                                FileAccess.Read,
                                FileShare.Read,
                                bufferSize: 64 * 1024,
                                FileOptions.SequentialScan);
                            ExtractValidatedEc3FromMp4(srcFs, esStream);
                        }
                    }

                    esStream.Flush();
                    if (esStream.Length == 0)
                    {
                        throw new InvalidDataException("Container did not yield any valid E-AC-3 or TrueHD frames.");
                    }
                    esStream.Position = 0;

                    reader.Dispose();
                    ownedStream?.Dispose();
                    TryDeleteFile(tempPath);

                    reader = extractedTrueHd
                        ? new MeridianLosslessPackingReader(esStream)
                        : new EnhancedAC3Reader(esStream);
                    ownedStream = esStream;
                    tempPath = esTemp;
                    reader.ReadHeader();
                    renderer = reader.GetRenderer();
                }
                catch
                {
                    esStream.Dispose();
                    TryDeleteFile(esTemp);
                    throw;
                }
            }

            if (renderer.Objects is null || renderer.Objects.Count == 0)
            {
                throw new InvalidDataException("Cavern decoded 0 audio objects/channels from the stream.");
            }

            // Configure Listener channel layout BEFORE creating Listener so
            // HeadphoneVirtualizer / channel buffers initialize cleanly at 48 kHz.
            ApplyStaticChannelLayout(_mode);

            int sr = reader.SampleRate >= 44100 ? reader.SampleRate : DefaultSampleRate;
            var listener = new Listener(false)
            {
                SampleRate = sr,
                UpdateRate = UpdateRate,
                MaximumSources = 128,
                Range = 1000f,
                Volume = _dialnormGain,
                LFEVolume = _lfeGain,
                Normalizer = 0f,
            };

            _reader = reader;
            _renderer = renderer;
            _listener = listener;
            _ownedStream = ownedStream;
            _tempChunkPath = tempPath;
            _sampleRate = listener.SampleRate;
            _totalSamples = reader.Length;
            _samplesRendered = 0;

            ConfigureListener(listener, renderer);

            int objCount = renderer.Objects.Count;
            Console.Error.WriteLine(
                $"[cavern-sidecar] opened stream: sr={_sampleRate}Hz, objects={objCount}, hasObjects={renderer.HasObjects}, len={_totalSamples}, renderCh={Listener.Channels.Length}, mode={_mode}");
            return (
                _sampleRate,
                2,
                renderer.HasObjects,
                (ushort)Math.Clamp(objCount, 0, ushort.MaxValue),
                _totalSamples);
        }
        catch
        {
            reader.Dispose();
            ownedStream?.Dispose();
            TryDeleteFile(tempPath);
            throw;
        }
    }

    private static void ApplyStaticChannelLayout(RenderMode mode)
    {
        switch (mode)
        {
            case RenderMode.Binaural:
                Listener.ReplaceChannels(2);
                Listener.HeadphoneVirtualizer = true;
                break;

            case RenderMode.Speaker:
                Listener.HeadphoneVirtualizer = false;
                // Render into a 7.1.4 spatial bed (12 channels) and fold down
                // with a gentle spatial stereo virtualizer matrix.
                Listener.ReplaceChannels(12);
                break;

            case RenderMode.Stereo:
            default:
                Listener.HeadphoneVirtualizer = false;
                Listener.ReplaceChannels(2);
                break;
        }
    }

    private void ConfigureListener(Listener listener, Renderer renderer)
    {
        listener.DetachAllSources();
        listener.Volume = _dialnormGain;
        listener.LFEVolume = _lfeGain;
        ApplyStaticChannelLayout(_mode);
        listener.AttachSources(renderer.Objects);
    }

    public void Seek(long samplePosition)
    {
        if (_reader is null)
        {
            throw new InvalidOperationException("No active stream.");
        }
        long clamped = Math.Max(0, samplePosition);
        if (_totalSamples > 0)
        {
            clamped = Math.Min(clamped, _totalSamples);
        }
        _reader.Seek(clamped);
        _samplesRendered = clamped;
    }

    /// <summary>
    /// Renders up to <paramref name="requestedFrames"/> stereo float32 frames
    /// and returns a slice of <see cref="_pcmWireScratch"/> containing little-endian
    /// interleaved L/R float32 bytes. Returns an empty span on EOF.
    /// </summary>
    public ReadOnlySpan<byte> ReadPcmBytes(int requestedFrames)
    {
        if (_listener is null || _reader is null)
        {
            return ReadOnlySpan<byte>.Empty;
        }
        if (_totalSamples > 0 && _samplesRendered >= _totalSamples)
        {
            return ReadOnlySpan<byte>.Empty;
        }

        int blocks = Math.Clamp((requestedFrames + UpdateRate - 1) / UpdateRate, 1, 8);
        int maxFrames = blocks * UpdateRate;
        if (_totalSamples > 0)
        {
            long remaining = _totalSamples - _samplesRendered;
            if (remaining <= 0)
            {
                return ReadOnlySpan<byte>.Empty;
            }
            if (remaining < maxFrames)
            {
                maxFrames = (int)remaining;
            }
        }

        EnsureScratchCapacity(maxFrames);

        int framesWritten = 0;
        while (framesWritten < maxFrames)
        {
            float[] rendered = _listener.Render();
            if (rendered is null || rendered.Length == 0)
            {
                break;
            }

            // Always read live Listener.Channels.Length so channel count can never desync.
            int channels = Math.Max(1, Listener.Channels.Length);
            int renderedFrames = rendered.Length / channels;
            int toCopy = Math.Min(renderedFrames, maxFrames - framesWritten);
            if (toCopy <= 0)
            {
                break;
            }

            if (channels == 2)
            {
                int dstBase = framesWritten * 2;
                int count = toCopy * 2;
                for (int i = 0; i < count; i++)
                {
                    _stereoScratch[dstBase + i] = SanitizeSample(rendered[i]);
                }
            }
            else
            {
                DownmixSpatialToStereo(rendered, channels, _stereoScratch, framesWritten, toCopy);
            }

            framesWritten += toCopy;
            _samplesRendered += toCopy;
        }

        if (framesWritten == 0)
        {
            return ReadOnlySpan<byte>.Empty;
        }

        int floatCount = framesWritten * 2;
        int byteCount = floatCount * sizeof(float);
        var wire = _pcmWireScratch.AsSpan(0, byteCount);
        for (int i = 0; i < floatCount; i++)
        {
            BinaryPrimitives.WriteSingleLittleEndian(wire.Slice(i * 4, 4), _stereoScratch[i]);
        }
        return wire;
    }

    private static float SanitizeSample(float s)
    {
        if (!float.IsFinite(s)) return 0.0f;
        return Math.Clamp(s, -1.0f, 1.0f);
    }

    private void EnsureScratchCapacity(int frames)
    {
        int floatsNeeded = frames * 2;
        if (_stereoScratch.Length < floatsNeeded)
        {
            _stereoScratch = new float[floatsNeeded];
        }
        int bytesNeeded = floatsNeeded * sizeof(float);
        if (_pcmWireScratch.Length < bytesNeeded)
        {
            _pcmWireScratch = new byte[bytesNeeded];
        }
    }

    /// <summary>
    /// Folds a 7.1.4 (12-channel) or multi-channel bed into a spatially widened
    /// 2-speaker stereo output with preserved LFE and height cues.
    /// Channel order for 7.1.4: L, R, C, LFE, RL, RR, SL, SR, TFL, TFR, TRL, TRR.
    /// </summary>
    private static void DownmixSpatialToStereo(
        float[] src,
        int ch,
        float[] dst,
        int dstFrameOffset,
        int frames)
    {
        const float centerGain = 0.70710678f;
        const float lfeGain = 0.50f;
        const float sideGain = 0.78f;
        const float rearGain = 0.65f;
        const float topFrontGain = 0.55f;
        const float topRearGain = 0.45f;
        const float crossFeed = -0.12f; // Subtle opposite-ear cancellation for speaker width

        for (int i = 0; i < frames; i++)
        {
            int s = i * ch;
            float l = SanitizeSample(src[s]);
            float r = ch > 1 ? SanitizeSample(src[s + 1]) : l;

            if (ch >= 3)
            {
                float c = SanitizeSample(src[s + 2]) * centerGain;
                l += c;
                r += c;
            }
            if (ch >= 4)
            {
                float lfe = SanitizeSample(src[s + 3]) * lfeGain;
                l += lfe;
                r += lfe;
            }
            if (ch >= 6)
            {
                float rl = SanitizeSample(src[s + 4]) * rearGain;
                float rr = SanitizeSample(src[s + 5]) * rearGain;
                l += rl + rr * crossFeed;
                r += rr + rl * crossFeed;
            }
            if (ch >= 8)
            {
                float sl = SanitizeSample(src[s + 6]) * sideGain;
                float sr = SanitizeSample(src[s + 7]) * sideGain;
                l += sl + sr * crossFeed;
                r += sr + sl * crossFeed;
            }
            if (ch >= 10)
            {
                l += SanitizeSample(src[s + 8]) * topFrontGain;
                r += SanitizeSample(src[s + 9]) * topFrontGain;
            }
            if (ch >= 12)
            {
                l += SanitizeSample(src[s + 10]) * topRearGain;
                r += SanitizeSample(src[s + 11]) * topRearGain;
            }

            int d = (dstFrameOffset + i) * 2;
            dst[d] = SanitizeSample(l);
            dst[d + 1] = SanitizeSample(r);
        }
    }

    public void Close()
    {
        _listener?.DetachAllSources();
        _listener = null;
        _renderer = null;

        if (_reader is not null)
        {
            try { _reader.Dispose(); } catch { /* ignore cleanup errors */ }
            _reader = null;
        }

        if (_ownedStream is not null)
        {
            try { _ownedStream.Dispose(); } catch { /* ignore */ }
            _ownedStream = null;
        }

        TryDeleteFile(_tempChunkPath);
        _tempChunkPath = null;
        _samplesRendered = 0;
        _totalSamples = 0;
    }

    /// <summary>
    /// Scans MP4 <c>mdat</c> box payloads and extracts ONLY validated E-AC-3
    /// syncframes (<c>0x0B 0x77</c>, <c>bsid &gt; 10</c>) with verified frame lengths,
    /// preventing non-audio or cover-art bytes inside <c>mdat</c> from corrupting
    /// <see cref="EnhancedAC3Reader"/>.
    /// </summary>
    private static void ExtractValidatedEc3FromMp4(Stream src, Stream dst)
    {
        byte[] boxHeader = new byte[16];
        long fileLen = src.Length;

        while (src.Position + 8 <= fileLen)
        {
            long boxStart = src.Position;
            int n = src.Read(boxHeader, 0, 8);
            if (n < 8) break;

            uint size32 = BinaryPrimitives.ReadUInt32BigEndian(boxHeader.AsSpan(0, 4));
            uint type = BinaryPrimitives.ReadUInt32BigEndian(boxHeader.AsSpan(4, 4));
            long headerSize = 8;
            long boxSize = size32;

            if (size32 == 1)
            {
                if (src.Read(boxHeader, 8, 8) < 8) break;
                boxSize = (long)BinaryPrimitives.ReadUInt64BigEndian(boxHeader.AsSpan(8, 8));
                headerSize = 16;
            }
            else if (size32 == 0)
            {
                boxSize = fileLen - boxStart;
            }

            if (boxSize < headerSize || boxStart + boxSize > fileLen) break;

            // 'mdat' = 0x6D646174
            if (type == 0x6D646174u)
            {
                long payloadStart = boxStart + headerSize;
                long payloadEnd = boxStart + boxSize;
                ExtractEc3SyncFramesFromRange(src, payloadStart, payloadEnd, dst);
            }

            src.Position = boxStart + boxSize;
        }
    }

    private static void ExtractEc3SyncFramesFromRange(Stream src, long start, long end, Stream dst)
    {
        const int maxFrameBytes = 8192;
        byte[] frameBuf = new byte[maxFrameBytes];
        byte[] probe = new byte[8];
        long pos = start;

        while (pos + 8 <= end)
        {
            src.Position = pos;
            if (src.Read(probe, 0, 8) < 8) break;

            if (probe[0] != 0x0B || probe[1] != 0x77)
            {
                pos++;
                continue;
            }

            int bsid = (probe[5] >> 3) & 0x1F;
            int frameBytes = 0;
            if (bsid > 10 && bsid <= 16)
            {
                // E-AC-3 frame size: (frmsiz + 1) * 2 bytes
                int frmsiz = ((probe[2] & 0x07) << 8) | probe[3];
                frameBytes = (frmsiz + 1) * 2;
            }

            if (frameBytes < 8 || frameBytes > maxFrameBytes || pos + frameBytes > end)
            {
                pos++;
                continue;
            }

            // Confirm next byte boundary is either another 0x0B 0x77 syncword or end of mdat
            if (pos + frameBytes + 2 <= end)
            {
                src.Position = pos + frameBytes;
                int b0 = src.ReadByte();
                int b1 = src.ReadByte();
                if (b0 != 0x0B || b1 != 0x77)
                {
                    pos++;
                    continue;
                }
            }

            src.Position = pos;
            int totalRead = 0;
            while (totalRead < frameBytes)
            {
                int r = src.Read(frameBuf, totalRead, frameBytes - totalRead);
                if (r <= 0) break;
                totalRead += r;
            }
            if (totalRead == frameBytes)
            {
                dst.Write(frameBuf, 0, frameBytes);
                pos += frameBytes;
            }
            else
            {
                break;
            }
        }
    }

    private static void TryDeleteFile(string? path)
    {
        if (string.IsNullOrEmpty(path)) return;
        try
        {
            if (File.Exists(path)) File.Delete(path);
        }
        catch
        {
            // Ignore temp cleanup races
        }
    }

    public void Dispose() => Close();
}

internal static class Program
{
    private const int MaxPayloadBytes = 16 * 1024 * 1024; // 16 MiB safety cap per frame

    public static int Main(string[] args)
    {
        // Capture the raw binary stdout pipe FIRST, then redirect ALL Console.Out
        // writes (including any Cavern / Cavern.Format diagnostics) to Console.Error
        // so not a single non-protocol byte can ever corrupt binary PCM frames.
        using var output = Console.OpenStandardOutput();
        Console.SetOut(Console.Error);

        if (args.Length > 0 && args[0] == "--self-test")
        {
            return RunSelfTest();
        }

        using var input = Console.OpenStandardInput();
        using var session = new DecoderSession();

        byte[] header = new byte[5];
        byte[] payloadBuf = new byte[64 * 1024];

        try
        {
            while (ReadExact(input, header, 5))
            {
                var cmd = (CommandType)header[0];
                uint payloadLen = BinaryPrimitives.ReadUInt32LittleEndian(header.AsSpan(1, 4));
                if (payloadLen > MaxPayloadBytes)
                {
                    WriteError(output, $"Frame payload too large: {payloadLen} bytes.");
                    return 2;
                }

                if (payloadLen > payloadBuf.Length)
                {
                    payloadBuf = new byte[payloadLen];
                }

                if (payloadLen > 0 && !ReadExact(input, payloadBuf, (int)payloadLen))
                {
                    break;
                }

                var payload = payloadBuf.AsSpan(0, (int)payloadLen);

                try
                {
                    switch (cmd)
                    {
                        case CommandType.Ping:
                            WriteFrame(output, ResponseType.Pong, ReadOnlySpan<byte>.Empty);
                            break;

                        case CommandType.SetMode:
                        {
                            if (payload.Length < 1)
                            {
                                WriteError(output, "SET_MODE requires at least 1 byte.");
                                break;
                            }
                            var mode = (RenderMode)payload[0];
                            float lfeGain = payload.Length >= 5
                                ? BinaryPrimitives.ReadSingleLittleEndian(payload.Slice(1, 4))
                                : 1.0f;
                            float dialnormGain = payload.Length >= 9
                                ? BinaryPrimitives.ReadSingleLittleEndian(payload.Slice(5, 4))
                                : 1.0f;
                            session.SetMode(mode, lfeGain, dialnormGain);
                            WriteFrame(output, ResponseType.Ok, ReadOnlySpan<byte>.Empty);
                            break;
                        }

                        case CommandType.OpenPath:
                        {
                            string path = Encoding.UTF8.GetString(payload);
                            var meta = session.OpenPath(path);
                            WriteMetadata(output, meta);
                            break;
                        }

                        case CommandType.OpenChunkStart:
                        {
                            long expected = payload.Length >= 8
                                ? BinaryPrimitives.ReadInt64LittleEndian(payload.Slice(0, 8))
                                : 0;
                            session.BeginChunkedInput(expected);
                            WriteFrame(output, ResponseType.Ok, ReadOnlySpan<byte>.Empty);
                            break;
                        }

                        case CommandType.OpenChunkData:
                        {
                            session.AppendChunk(payload);
                            WriteFrame(output, ResponseType.Ok, ReadOnlySpan<byte>.Empty);
                            break;
                        }

                        case CommandType.OpenChunkEnd:
                        {
                            var meta = session.FinishChunkedInput();
                            WriteMetadata(output, meta);
                            break;
                        }

                        case CommandType.Seek:
                        {
                            if (payload.Length < 8)
                            {
                                WriteError(output, "SEEK requires an 8-byte little-endian sample index.");
                                break;
                            }
                            long samplePos = BinaryPrimitives.ReadInt64LittleEndian(payload.Slice(0, 8));
                            session.Seek(samplePos);
                            WriteFrame(output, ResponseType.Ok, ReadOnlySpan<byte>.Empty);
                            break;
                        }

                        case CommandType.ReadFrames:
                        {
                            int requested = payload.Length >= 4
                                ? (int)BinaryPrimitives.ReadUInt32LittleEndian(payload.Slice(0, 4))
                                : 4096;
                            var pcm = session.ReadPcmBytes(requested);
                            if (pcm.IsEmpty)
                            {
                                WriteFrame(output, ResponseType.Eof, ReadOnlySpan<byte>.Empty);
                            }
                            else
                            {
                                WriteFrame(output, ResponseType.Pcm, pcm);
                            }
                            break;
                        }

                        case CommandType.Stop:
                            session.Close();
                            WriteFrame(output, ResponseType.Ok, ReadOnlySpan<byte>.Empty);
                            break;

                        case CommandType.Shutdown:
                            session.Close();
                            WriteFrame(output, ResponseType.Ok, ReadOnlySpan<byte>.Empty);
                            return 0;

                        default:
                            WriteError(output, $"Unknown command opcode: 0x{(byte)cmd:X2}");
                            break;
                    }
                }
                catch (Exception ex)
                {
                    Console.Error.WriteLine($"[cavern-sidecar] command 0x{(byte)cmd:X2} failed: {ex.Message}");
                    WriteError(output, ex.Message);
                }
            }
        }
        catch (Exception ex)
        {
            Console.Error.WriteLine($"[cavern-sidecar] fatal error: {ex}");
            return 1;
        }

        return 0;
    }

    private static int RunSelfTest()
    {
        try
        {
            const int sr = 48000;
            const int updateRate = 1024;
            float[] sine = new float[updateRate * 2];
            for (int i = 0; i < sine.Length; i++)
            {
                sine[i] = MathF.Sin(2.0f * MathF.PI * 1000.0f * i / sr) * 0.5f;
            }
            var clip = new Clip(sine, 1, sr);

            foreach (bool virtualizer in new[] { false, true })
            {
                Listener.ReplaceChannels(2);
                Listener.HeadphoneVirtualizer = virtualizer;
                var listener = new Listener(false)
                {
                    SampleRate = sr,
                    UpdateRate = updateRate,
                    MaximumSources = 128,
                    Range = 1000f,
                    Normalizer = 0f,
                };
                var src = new Source
                {
                    Clip = clip,
                    Position = new System.Numerics.Vector3(0, 0, 1),
                    Volume = 1.0f,
                };
                listener.AttachSource(src);
                float[] rendered = listener.Render();
                listener.DetachAllSources();

                if (rendered is null || rendered.Length != updateRate * Listener.Channels.Length)
                {
                    Console.Error.WriteLine(
                        $"[cavern-sidecar] self-test FAILED (virtualizer={virtualizer}): unexpected length {rendered?.Length ?? 0}");
                    return 1;
                }

                float peak = 0f;
                foreach (float sample in rendered)
                {
                    if (!float.IsFinite(sample))
                    {
                        Console.Error.WriteLine(
                            $"[cavern-sidecar] self-test FAILED (virtualizer={virtualizer}): non-finite sample");
                        return 1;
                    }
                    peak = MathF.Max(peak, MathF.Abs(sample));
                }
                if (peak < 0.01f || peak > 4.0f)
                {
                    Console.Error.WriteLine(
                        $"[cavern-sidecar] self-test FAILED (virtualizer={virtualizer}): abnormal peak={peak}");
                    return 1;
                }
            }

            Console.Error.WriteLine(
                $"[cavern-sidecar] self-test OK: Cavern {Listener.Version}, verified finite bounded stereo & binaural PCM.");
            return 0;
        }
        catch (Exception ex)
        {
            Console.Error.WriteLine($"[cavern-sidecar] self-test FAILED: {ex}");
            return 1;
        }
    }

    private static void WriteMetadata(
        Stream output,
        (int SampleRate, ushort Channels, bool HasObjects, ushort ObjectCount, long TotalSamples) meta)
    {
        Span<byte> buf = stackalloc byte[17];
        BinaryPrimitives.WriteUInt32LittleEndian(buf.Slice(0, 4), (uint)meta.SampleRate);
        BinaryPrimitives.WriteUInt16LittleEndian(buf.Slice(4, 2), meta.Channels);
        buf[6] = meta.HasObjects ? (byte)1 : (byte)0;
        BinaryPrimitives.WriteUInt16LittleEndian(buf.Slice(7, 2), meta.ObjectCount);
        BinaryPrimitives.WriteInt64LittleEndian(buf.Slice(9, 8), meta.TotalSamples);
        WriteFrame(output, ResponseType.Metadata, buf);
    }

    private static void WriteError(Stream output, string message)
    {
        byte[] bytes = Encoding.UTF8.GetBytes(message);
        WriteFrame(output, ResponseType.Error, bytes);
    }

    private static void WriteFrame(Stream output, ResponseType type, ReadOnlySpan<byte> payload)
    {
        Span<byte> header = stackalloc byte[5];
        header[0] = (byte)type;
        BinaryPrimitives.WriteUInt32LittleEndian(header.Slice(1, 4), (uint)payload.Length);
        output.Write(header);
        if (!payload.IsEmpty)
        {
            output.Write(payload);
        }
        output.Flush();
    }

    private static bool ReadExact(Stream stream, byte[] buffer, int count)
    {
        int readTotal = 0;
        while (readTotal < count)
        {
            int n = stream.Read(buffer, readTotal, count - readTotal);
            if (n <= 0)
            {
                return false;
            }
            readTotal += n;
        }
        return true;
    }
}
