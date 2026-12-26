#ifdef _WIN32

#ifndef WIN32_LEAN_AND_MEAN
#define WIN32_LEAN_AND_MEAN
#endif
#include <windows.h>
#include <mmdeviceapi.h>
#include <audioclient.h>
#include <spatialaudioclient.h>
#include <propidl.h>
#include <math.h>
#include <stdint.h>
#include <string.h>
#include <atomic>
#include <mutex>
#include <thread>
#include <vector>

namespace {

// Exact 12-channel Dolby Atmos 7.1.4 static AudioObjectType channel order:
// [0] FL, [1] FR, [2] FC, [3] LFE, [4] SL, [5] SR, [6] RL, [7] RR, [8] TFL, [9] TFR, [10] TRL, [11] TRR
static constexpr AudioObjectType kAtmos714Channels[12] = {
    AudioObjectType_FrontLeft,
    AudioObjectType_FrontRight,
    AudioObjectType_FrontCenter,
    AudioObjectType_LowFrequency,
    AudioObjectType_SideLeft,
    AudioObjectType_SideRight,
    AudioObjectType_BackLeft,
    AudioObjectType_BackRight,
    AudioObjectType_TopFrontLeft,
    AudioObjectType_TopFrontRight,
    AudioObjectType_TopBackLeft,
    AudioObjectType_TopBackRight,
};

static constexpr AudioObjectType kAtmos714Mask = static_cast<AudioObjectType>(
    AudioObjectType_FrontLeft |
    AudioObjectType_FrontRight |
    AudioObjectType_FrontCenter |
    AudioObjectType_LowFrequency |
    AudioObjectType_SideLeft |
    AudioObjectType_SideRight |
    AudioObjectType_BackLeft |
    AudioObjectType_BackRight |
    AudioObjectType_TopFrontLeft |
    AudioObjectType_TopFrontRight |
    AudioObjectType_TopBackLeft |
    AudioObjectType_TopBackRight);

static constexpr AudioObjectType kAtmosHeightMask = static_cast<AudioObjectType>(
    AudioObjectType_TopFrontLeft |
    AudioObjectType_TopFrontRight |
    AudioObjectType_TopBackLeft |
    AudioObjectType_TopBackRight);

static HRESULT ActivateDefaultSpatialClient(ISpatialAudioClient** outClient) {
    *outClient = nullptr;
    IMMDeviceEnumerator* enumerator = nullptr;
    HRESULT hr = CoCreateInstance(
        __uuidof(MMDeviceEnumerator),
        nullptr,
        CLSCTX_ALL,
        __uuidof(IMMDeviceEnumerator),
        reinterpret_cast<void**>(&enumerator));
    if (FAILED(hr) || !enumerator) {
        return FAILED(hr) ? hr : E_FAIL;
    }

    IMMDevice* device = nullptr;
    hr = enumerator->GetDefaultAudioEndpoint(eRender, eMultimedia, &device);
    enumerator->Release();
    if (FAILED(hr) || !device) {
        return FAILED(hr) ? hr : E_FAIL;
    }

    hr = device->Activate(
        __uuidof(ISpatialAudioClient),
        CLSCTX_INPROC_SERVER,
        nullptr,
        reinterpret_cast<void**>(outClient));
    device->Release();
    return hr;
}

struct VoidWindowsAtmos714 {
    uint32_t sample_rate = 48000;
    std::atomic<bool> playing{false};
    std::atomic<bool> stop_requested{false};
    std::atomic<bool> failed{false};
    std::atomic<float> volume{1.0f};
    std::mutex ring_mtx;
    std::vector<float> ring; // interleaved 12-channel ring buffer
    size_t ring_read = 0;
    size_t ring_write = 0;
    size_t ring_count = 0;
    size_t ring_cap = 0;
    std::thread render_thread;

    VoidWindowsAtmos714(uint32_t sr) : sample_rate(sr) {
        // ~1.5 seconds of 12-channel float32 audio
        ring_cap = static_cast<size_t>(sr) * 12 * 3 / 2;
        ring.assign(ring_cap, 0.0f);
    }

    size_t vacant_floats() {
        std::lock_guard<std::mutex> lk(ring_mtx);
        return ring_cap - ring_count;
    }

    void flush() {
        std::lock_guard<std::mutex> lk(ring_mtx);
        ring_read = 0;
        ring_write = 0;
        ring_count = 0;
    }

    bool push(const float* data, uint32_t frames) {
        size_t floats = static_cast<size_t>(frames) * 12;
        std::lock_guard<std::mutex> lk(ring_mtx);
        if (floats > ring_cap - ring_count) {
            return false;
        }
        size_t first = ring_cap - ring_write;
        if (first > floats) first = floats;
        memcpy(&ring[ring_write], data, first * sizeof(float));
        if (floats > first) {
            memcpy(&ring[0], data + first, (floats - first) * sizeof(float));
        }
        ring_write = (ring_write + floats) % ring_cap;
        ring_count += floats;
        return true;
    }

    size_t pop_frames(float* dst, size_t max_frames) {
        std::lock_guard<std::mutex> lk(ring_mtx);
        size_t avail_frames = ring_count / 12;
        size_t take_frames = avail_frames < max_frames ? avail_frames : max_frames;
        size_t floats = take_frames * 12;
        if (floats == 0) return 0;
        size_t first = ring_cap - ring_read;
        if (first > floats) first = floats;
        memcpy(dst, &ring[ring_read], first * sizeof(float));
        if (floats > first) {
            memcpy(dst + first, &ring[0], (floats - first) * sizeof(float));
        }
        ring_read = (ring_read + floats) % ring_cap;
        ring_count -= floats;
        return take_frames;
    }
};

static void RenderThreadProc(VoidWindowsAtmos714* ctx, HANDLE ready_evt, std::atomic<bool>* init_ok) {
    HRESULT co_hr = CoInitializeEx(nullptr, COINIT_MULTITHREADED);
    bool com_inited = SUCCEEDED(co_hr);

    ISpatialAudioClient* client = nullptr;
    ISpatialAudioObjectRenderStream* stream = nullptr;
    ISpatialAudioObject* objects[12] = {};
    HANDLE buffer_event = CreateEventW(nullptr, FALSE, FALSE, nullptr);

    auto cleanup = [&]() {
        if (stream) {
            stream->Stop();
        }
        for (int i = 0; i < 12; ++i) {
            if (objects[i]) {
                objects[i]->Release();
                objects[i] = nullptr;
            }
        }
        if (stream) {
            stream->Release();
            stream = nullptr;
        }
        if (client) {
            client->Release();
            client = nullptr;
        }
        if (buffer_event) {
            CloseHandle(buffer_event);
            buffer_event = nullptr;
        }
        if (com_inited) {
            CoUninitialize();
        }
    };

    if (!buffer_event || FAILED(ActivateDefaultSpatialClient(&client)) || !client) {
        init_ok->store(false);
        ctx->failed.store(true);
        SetEvent(ready_evt);
        cleanup();
        return;
    }

    WAVEFORMATEX wfx;
    memset(&wfx, 0, sizeof(wfx));
    wfx.wFormatTag = WAVE_FORMAT_IEEE_FLOAT;
    wfx.nChannels = 1;
    wfx.nSamplesPerSec = ctx->sample_rate;
    wfx.wBitsPerSample = 32;
    wfx.nBlockAlign = 4;
    wfx.nAvgBytesPerSec = ctx->sample_rate * 4;
    wfx.cbSize = 0;

    if (FAILED(client->IsAudioObjectFormatSupported(&wfx))) {
        init_ok->store(false);
        ctx->failed.store(true);
        SetEvent(ready_evt);
        cleanup();
        return;
    }

    SpatialAudioObjectRenderStreamActivationParams params;
    memset(&params, 0, sizeof(params));
    params.ObjectFormat = &wfx;
    params.StaticObjectTypeMask = kAtmos714Mask;
    params.MinDynamicObjectCount = 0;
    params.MaxDynamicObjectCount = 0;
    params.Category = AudioCategory_Movie;
    params.EventHandle = buffer_event;
    params.NotifyObject = nullptr;

    PROPVARIANT pv;
    PropVariantInit(&pv);
    pv.vt = VT_BLOB;
    pv.blob.cbSize = sizeof(params);
    pv.blob.pBlobData = reinterpret_cast<BYTE*>(&params);

    HRESULT hr = client->ActivateSpatialAudioStream(
        &pv,
        __uuidof(ISpatialAudioObjectRenderStream),
        reinterpret_cast<void**>(&stream));
    if (FAILED(hr) || !stream) {
        init_ok->store(false);
        ctx->failed.store(true);
        SetEvent(ready_evt);
        cleanup();
        return;
    }

    hr = stream->Start();
    if (FAILED(hr)) {
        init_ok->store(false);
        ctx->failed.store(true);
        SetEvent(ready_evt);
        cleanup();
        return;
    }

    init_ok->store(true);
    SetEvent(ready_evt);

    std::vector<float> scratch;
    float gain = 0.0f;
    const float fade_step = 1.0f / (static_cast<float>(ctx->sample_rate) * 0.012f);

    while (!ctx->stop_requested.load(std::memory_order_acquire)) {
        DWORD wait_res = WaitForSingleObject(buffer_event, 40);
        if (ctx->stop_requested.load(std::memory_order_acquire)) {
            break;
        }
        if (wait_res != WAIT_OBJECT_0) {
            continue;
        }

        UINT32 avail_dynamic = 0;
        UINT32 frame_count = 0;
        hr = stream->BeginUpdatingAudioObjects(&avail_dynamic, &frame_count);
        if (FAILED(hr)) {
            ctx->failed.store(true);
            break;
        }

        if (frame_count > 0) {
            if (scratch.size() < static_cast<size_t>(frame_count) * 12) {
                scratch.resize(static_cast<size_t>(frame_count) * 12);
            }
            bool want_play = ctx->playing.load(std::memory_order_acquire);
            size_t popped = (want_play || gain > 0.0f) ? ctx->pop_frames(scratch.data(), frame_count) : 0;
            float vol = ctx->volume.load(std::memory_order_relaxed);

            for (int ch = 0; ch < 12; ++ch) {
                if (!objects[ch]) {
                    stream->ActivateSpatialAudioObject(kAtmos714Channels[ch], &objects[ch]);
                }
                if (!objects[ch]) continue;
                BYTE* buf_bytes = nullptr;
                UINT32 buf_len = 0;
                if (SUCCEEDED(objects[ch]->GetBuffer(&buf_bytes, &buf_len)) && buf_bytes) {
                    float* dst = reinterpret_cast<float*>(buf_bytes);
                    UINT32 max_f = buf_len / sizeof(float);
                    UINT32 n = frame_count < max_f ? frame_count : max_f;
                    float g = gain;
                    for (UINT32 i = 0; i < n; ++i) {
                        if (want_play) {
                            g = g + fade_step;
                            if (g > 1.0f) g = 1.0f;
                        } else {
                            g = g - fade_step;
                            if (g < 0.0f) g = 0.0f;
                        }
                        float sample = (i < popped) ? scratch[i * 12 + ch] : 0.0f;
                        dst[i] = sample * vol * g;
                    }
                    if (ch == 11) {
                        gain = g;
                    }
                }
            }
        }

        hr = stream->EndUpdatingAudioObjects();
        if (FAILED(hr)) {
            ctx->failed.store(true);
            break;
        }
    }

    cleanup();
}

} // namespace

extern "C" {

bool void_windows_atmos_is_supported(void) {
    HRESULT co_hr = CoInitializeEx(nullptr, COINIT_MULTITHREADED);
    bool com_inited = SUCCEEDED(co_hr);

    ISpatialAudioClient* client = nullptr;
    bool supported = false;
    if (SUCCEEDED(ActivateDefaultSpatialClient(&client)) && client) {
        HRESULT avail = client->IsSpatialAudioStreamAvailable(
            __uuidof(ISpatialAudioObjectRenderStream),
            nullptr);
        if (SUCCEEDED(avail)) {
            AudioObjectType mask = AudioObjectType_None;
            if (SUCCEEDED(client->GetNativeStaticObjectTypeMask(&mask))) {
                if ((mask & kAtmosHeightMask) == kAtmosHeightMask) {
                    supported = true;
                }
            }
        }
        client->Release();
    }

    if (com_inited) {
        CoUninitialize();
    }
    return supported;
}

void* void_windows_atmos_714_create(uint32_t sample_rate) {
    if (sample_rate < 44100 || sample_rate > 192000) {
        sample_rate = 48000;
    }
    auto* ctx = new VoidWindowsAtmos714(sample_rate);
    HANDLE ready_evt = CreateEventW(nullptr, TRUE, FALSE, nullptr);
    if (!ready_evt) {
        delete ctx;
        return nullptr;
    }
    std::atomic<bool> init_ok{false};
    ctx->render_thread = std::thread(RenderThreadProc, ctx, ready_evt, &init_ok);
    WaitForSingleObject(ready_evt, 3000);
    CloseHandle(ready_evt);

    if (!init_ok.load()) {
        ctx->stop_requested.store(true);
        if (ctx->render_thread.joinable()) {
            ctx->render_thread.join();
        }
        delete ctx;
        return nullptr;
    }
    return ctx;
}

void void_windows_atmos_714_destroy(void* handle) {
    if (!handle) return;
    auto* ctx = static_cast<VoidWindowsAtmos714*>(handle);
    ctx->stop_requested.store(true, std::memory_order_release);
    if (ctx->render_thread.joinable()) {
        ctx->render_thread.join();
    }
    delete ctx;
}

bool void_windows_atmos_714_start(void* handle) {
    if (!handle) return false;
    auto* ctx = static_cast<VoidWindowsAtmos714*>(handle);
    if (ctx->failed.load(std::memory_order_acquire)) return false;
    ctx->playing.store(true, std::memory_order_release);
    return true;
}

void void_windows_atmos_714_pause(void* handle) {
    if (!handle) return;
    auto* ctx = static_cast<VoidWindowsAtmos714*>(handle);
    ctx->playing.store(false, std::memory_order_release);
}

void void_windows_atmos_714_flush(void* handle) {
    if (!handle) return;
    auto* ctx = static_cast<VoidWindowsAtmos714*>(handle);
    ctx->flush();
}

void void_windows_atmos_714_set_volume(void* handle, float volume) {
    if (!handle || !isfinite(volume)) return;
    if (volume < 0.0f) volume = 0.0f;
    if (volume > 1.0f) volume = 1.0f;
    auto* ctx = static_cast<VoidWindowsAtmos714*>(handle);
    ctx->volume.store(volume, std::memory_order_relaxed);
}

bool void_windows_atmos_714_is_ready_for_more(void* handle) {
    if (!handle) return false;
    auto* ctx = static_cast<VoidWindowsAtmos714*>(handle);
    if (ctx->failed.load(std::memory_order_acquire)) return false;
    return ctx->vacant_floats() >= 4096 * 12;
}

bool void_windows_atmos_714_has_failed(void* handle) {
    if (!handle) return true;
    auto* ctx = static_cast<VoidWindowsAtmos714*>(handle);
    return ctx->failed.load(std::memory_order_acquire);
}

bool void_windows_atmos_714_enqueue(void* handle, const float* interleaved_12ch, uint32_t frames) {
    if (!handle || !interleaved_12ch || frames == 0) return false;
    auto* ctx = static_cast<VoidWindowsAtmos714*>(handle);
    if (ctx->failed.load(std::memory_order_acquire)) return false;
    return ctx->push(interleaved_12ch, frames);
}

} // extern "C"

#endif // _WIN32
