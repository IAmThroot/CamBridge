#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#include <dshow.h>
#include <initguid.h>
#include <olectl.h>
#include <stdint.h>
#include <string.h>
#include <wchar.h>
#include <atomic>
#include <memory>
#include <new>
#include <vector>

// {7B4C1D90-6E2A-4A5B-9C3E-1F2A3B4C5D6E}
DEFINE_GUID(CLSID_CamBridgeVCam,
    0x7b4c1d90, 0x6e2a, 0x4a5b, 0x9c, 0x3e, 0x1f, 0x2a, 0x3b, 0x4c, 0x5d, 0x6e);

static const wchar_t* kClsidStr = L"{7B4C1D90-6E2A-4A5B-9C3E-1F2A3B4C5D6E}";
static const wchar_t* kShmName = L"Local\\CamBridgeVCam_v3";
static const wchar_t* kFrameMutex = L"Local\\CamBridgeVCamFrame_v3";
static const wchar_t* kPublisher = L"Local\\CamBridgeVCamPublisher_v3";
static const wchar_t* kDevName = L"CamBridge";
static const uint32_t kMagic = 0x43414D42; // "CAMB"
static const uint32_t kVersion = 3;
static const size_t kMaxBytes = 1920 * 1080 * 3;

struct SharedHeader {
    uint32_t magic;
    uint32_t version;
    uint32_t width;
    uint32_t height;
    uint32_t active;
};
static_assert(sizeof(SharedHeader) == 20, "shared frame header must match the Rust layout");

// IAMFilterData is declared in the SDK's Filter Mapper sample rather than dshow.h.
static const GUID kFilterDataSerializerIID = {
    0x97f7c4d4, 0x547b, 0x4a5f, {0x83, 0x32, 0x53, 0x64, 0x30, 0xad, 0x2e, 0x4d}
};
struct FilterDataSerializer : IUnknown {
    virtual HRESULT STDMETHODCALLTYPE ParseFilterData(BYTE*, ULONG, BYTE**) = 0;
    virtual HRESULT STDMETHODCALLTYPE CreateFilterData(REGFILTER2*, BYTE**, ULONG*) = 0;
};

static LONG g_dllRefs = 0;
static HMODULE g_hModule = nullptr;

static size_t BgrStride(uint32_t width) {
    return ((size_t)width * 3 + 3) & ~(size_t)3;
}

static HRESULT FillVideoMediaType(AM_MEDIA_TYPE* pmt, uint32_t w, uint32_t h) {
    ZeroMemory(pmt, sizeof(*pmt));
    pmt->majortype = MEDIATYPE_Video;
    pmt->subtype = MEDIASUBTYPE_RGB24;
    pmt->bFixedSizeSamples = TRUE;
    pmt->bTemporalCompression = FALSE;
    pmt->lSampleSize = (ULONG)(BgrStride(w) * h);
    pmt->formattype = FORMAT_VideoInfo;
    pmt->cbFormat = sizeof(VIDEOINFOHEADER);
    pmt->pbFormat = (BYTE*)CoTaskMemAlloc(sizeof(VIDEOINFOHEADER));
    if (!pmt->pbFormat) {
        pmt->cbFormat = 0;
        return E_OUTOFMEMORY;
    }
    VIDEOINFOHEADER* vih = (VIDEOINFOHEADER*)pmt->pbFormat;
    ZeroMemory(vih, sizeof(*vih));
    vih->AvgTimePerFrame = 333333; // ~30 fps
    vih->dwBitRate = w * h * 3 * 8 * 30;
    vih->bmiHeader.biSize = sizeof(BITMAPINFOHEADER);
    vih->bmiHeader.biWidth = (LONG)w;
    vih->bmiHeader.biHeight = (LONG)h; // positive = bottom-up RGB24/BGR24
    vih->bmiHeader.biPlanes = 1;
    vih->bmiHeader.biBitCount = 24;
    vih->bmiHeader.biCompression = BI_RGB;
    vih->bmiHeader.biSizeImage = pmt->lSampleSize;
    return S_OK;
}

// Call only on an owned, validated RGB24 media type, before offering it downstream.
static void NormalizeVideoFormat(AM_MEDIA_TYPE& type, REFERENCE_TIME defaultInterval) {
    auto& video = *reinterpret_cast<VIDEOINFOHEADER*>(type.pbFormat);
    if (!video.AvgTimePerFrame) video.AvgTimePerFrame = defaultInterval ? defaultInterval : 333333;
    type.lSampleSize = (ULONG)(BgrStride(video.bmiHeader.biWidth) * video.bmiHeader.biHeight);
    video.bmiHeader.biSizeImage = type.lSampleSize;
    video.dwBitRate = (DWORD)((uint64_t)type.lSampleSize * 8 * 10000000 / video.AvgTimePerFrame);
}

static void FreeMediaType(AM_MEDIA_TYPE* pmt) {
    if (!pmt) return;
    if (pmt->cbFormat && pmt->pbFormat) {
        CoTaskMemFree(pmt->pbFormat);
        pmt->pbFormat = nullptr;
        pmt->cbFormat = 0;
    }
    if (pmt->pUnk) {
        pmt->pUnk->Release();
        pmt->pUnk = nullptr;
    }
}

static HRESULT CopyMediaType(AM_MEDIA_TYPE* dst, const AM_MEDIA_TYPE* src) {
    *dst = *src;
    if (src->cbFormat && src->pbFormat) {
        dst->pbFormat = (BYTE*)CoTaskMemAlloc(src->cbFormat);
        if (!dst->pbFormat) return E_OUTOFMEMORY;
        CopyMemory(dst->pbFormat, src->pbFormat, src->cbFormat);
    }
    if (dst->pUnk) dst->pUnk->AddRef();
    return S_OK;
}

static void ScaleBgr24(const uint8_t* src, uint32_t sw, uint32_t sh, uint8_t* dst, uint32_t dw, uint32_t dh) {
    const size_t stride = BgrStride(dw);
    if (sw == dw && sh == dh && stride == (size_t)sw * 3) {
        CopyMemory(dst, src, stride * dh);
        return;
    }

    uint32_t w = dw, h = dh;
    if ((uint64_t)sw * dh > (uint64_t)sh * dw) {
        h = (uint32_t)((uint64_t)sh * dw / sw);
        if (!h) h = 1;
    } else {
        w = (uint32_t)((uint64_t)sw * dh / sh);
        if (!w) w = 1;
    }
    const uint32_t x0 = (dw - w) / 2, y0 = (dh - h) / 2;
    if (w != dw || h != dh || stride != (size_t)dw * 3) ZeroMemory(dst, stride * dh);
    const uint32_t xStep = sw / w, xRemainder = sw % w;
    for (uint32_t dy = 0; dy < h; ++dy) {
        const uint32_t sy = (uint32_t)((uint64_t)dy * sh / h);
        const uint8_t* srcRow = src + (size_t)sy * sw * 3;
        uint8_t* dstRow = dst + (size_t)(dy + y0) * stride + (size_t)x0 * 3;
        uint32_t sx = 0, remainder = 0;
        for (uint32_t dx = 0; dx < w; ++dx) {
            CopyMemory(dstRow + (size_t)dx * 3, srcRow + (size_t)sx * 3, 3);
            sx += xStep;
            remainder += xRemainder;
            if (remainder >= w) {
                remainder -= w;
                ++sx;
            }
        }
    }
}

struct Resolution { uint32_t w, h; };
static const Resolution kDefaultCaps[] = {
    { 1280, 720 },
    { 1920, 1080 },
    { 720, 1280 },
    { 1080, 1920 },
};

class CamBridgeFilter;
class CamBridgePin;

class EnumMediaTypesImpl : public IEnumMediaTypes {
    LONG m_ref;
    ULONG m_idx;
    Resolution m_caps[4];
    ULONG m_count;
    bool m_hasSingle;
    AM_MEDIA_TYPE m_single;
public:
    EnumMediaTypesImpl(const Resolution* caps, ULONG count, ULONG idx = 0)
        : m_ref(1), m_idx(idx), m_count(count > 4 ? 4 : count), m_hasSingle(false) {
        ZeroMemory(&m_single, sizeof(m_single));
        for (ULONG i = 0; i < m_count; ++i) m_caps[i] = caps[i];
        InterlockedIncrement(&g_dllRefs);
    }
    static HRESULT CreateSingle(const AM_MEDIA_TYPE& type, ULONG index, IEnumMediaTypes** out) {
        *out = nullptr;
        auto* enumerator = new (std::nothrow) EnumMediaTypesImpl(nullptr, 0, index);
        if (!enumerator) return E_OUTOFMEMORY;
        HRESULT hr = CopyMediaType(&enumerator->m_single, &type);
        if (FAILED(hr)) {
            enumerator->Release();
            return hr;
        }
        enumerator->m_hasSingle = true;
        enumerator->m_count = 1;
        *out = enumerator;
        return S_OK;
    }
    ~EnumMediaTypesImpl() {
        if (m_hasSingle) FreeMediaType(&m_single);
        InterlockedDecrement(&g_dllRefs);
    }

    HRESULT STDMETHODCALLTYPE QueryInterface(REFIID riid, void** ppv) override {
        if (!ppv) return E_POINTER;
        if (riid == IID_IUnknown || riid == IID_IEnumMediaTypes) {
            *ppv = static_cast<IEnumMediaTypes*>(this);
            AddRef();
            return S_OK;
        }
        *ppv = nullptr;
        return E_NOINTERFACE;
    }
    ULONG STDMETHODCALLTYPE AddRef() override { return InterlockedIncrement(&m_ref); }
    ULONG STDMETHODCALLTYPE Release() override {
        LONG r = InterlockedDecrement(&m_ref);
        if (r == 0) delete this;
        return r;
    }

    HRESULT STDMETHODCALLTYPE Next(ULONG c, AM_MEDIA_TYPE** pp, ULONG* fetched) override {
        if (!pp) return E_POINTER;
        if (!fetched && c > 1) return E_POINTER;
        ULONG n = 0;
        while (n < c && m_idx < m_count) {
            AM_MEDIA_TYPE* mt = (AM_MEDIA_TYPE*)CoTaskMemAlloc(sizeof(AM_MEDIA_TYPE));
            HRESULT hr = mt
                ? (m_hasSingle ? CopyMediaType(mt, &m_single)
                               : FillVideoMediaType(mt, m_caps[m_idx].w, m_caps[m_idx].h))
                : E_OUTOFMEMORY;
            if (FAILED(hr)) {
                if (mt) CoTaskMemFree(mt);
                for (ULONG i = 0; i < n; ++i) {
                    FreeMediaType(pp[i]);
                    CoTaskMemFree(pp[i]);
                    pp[i] = nullptr;
                }
                m_idx -= n;
                if (fetched) *fetched = 0;
                return E_OUTOFMEMORY;
            }
            pp[n++] = mt;
            m_idx++;
        }
        if (fetched) *fetched = n;
        return (n == c) ? S_OK : S_FALSE;
    }
    HRESULT STDMETHODCALLTYPE Skip(ULONG c) override {
        const ULONG remaining = m_idx < m_count ? m_count - m_idx : 0;
        const ULONG skipped = c < remaining ? c : remaining;
        m_idx += skipped;
        return (skipped == c) ? S_OK : S_FALSE;
    }
    HRESULT STDMETHODCALLTYPE Reset() override { m_idx = 0; return S_OK; }
    HRESULT STDMETHODCALLTYPE Clone(IEnumMediaTypes** pp) override {
        if (!pp) return E_POINTER;
        if (m_hasSingle) return CreateSingle(m_single, m_idx, pp);
        *pp = new (std::nothrow) EnumMediaTypesImpl(m_caps, m_count, m_idx);
        return *pp ? S_OK : E_OUTOFMEMORY;
    }
};

class CamBridgePin : public IPin, public IAMStreamConfig, public IKsPropertySet, public IQualityControl {
    LONG m_ref;
    CamBridgeFilter* m_filter;
    IPin* m_connected;
    IMemInputPin* m_inputPin;
    IMemAllocator* m_alloc;
    AM_MEDIA_TYPE m_mt;
    uint32_t m_width;
    uint32_t m_height;
    REFERENCE_TIME m_frameInterval;
    REFERENCE_TIME m_accumulatedStreamTime;
    REFERENCE_TIME m_lastRtStart;
    bool m_mtValid;
    bool m_formatExplicit;
    // Borrowed only during synchronous graph calls in SetFormat, protected by m_cs.
    IPin* m_reconnectPeer = nullptr;
    const AM_MEDIA_TYPE* m_reconnectType = nullptr;
    HANDLE m_thread;
    HANDLE m_stopEvent;
    CRITICAL_SECTION m_cs;
    CONDITION_VARIABLE m_stopped;
    bool m_stopping = false;
    bool m_disconnecting = false;
    // Set while Connect negotiates outside m_cs; a second Connect must not
    // pass the not-connected check and overwrite the first one's adoption.
    bool m_connecting = false;

    static DWORD WINAPI ThreadProc(LPVOID param) {
        auto* pin = static_cast<CamBridgePin*>(param);
        return pin->StreamLoop(pin->m_stopEvent);
    }

    DWORD StreamLoop(HANDLE stopEvent);

    bool IsValidMediaType(const AM_MEDIA_TYPE* pmt) const {
        if (!pmt || pmt->majortype != MEDIATYPE_Video || pmt->subtype != MEDIASUBTYPE_RGB24) return false;
        if (pmt->formattype != FORMAT_VideoInfo || pmt->cbFormat < sizeof(VIDEOINFOHEADER) || !pmt->pbFormat) return false;
        const VIDEOINFOHEADER* vih = (const VIDEOINFOHEADER*)pmt->pbFormat;
        LONG w = vih->bmiHeader.biWidth;
        LONG h = vih->bmiHeader.biHeight;
        if (w <= 0 || h <= 0 || (uint64_t)BgrStride(w) * h > kMaxBytes) return false;
        if (vih->AvgTimePerFrame != 0 && (vih->AvgTimePerFrame < 166666 || vih->AvgTimePerFrame > 10000000)) return false;
        return vih->bmiHeader.biBitCount == 24 && vih->bmiHeader.biCompression == BI_RGB;
    }

    // Caller holds m_cs. A zero interval is a request to use the selected rate.
    bool AcceptsFormat(const AM_MEDIA_TYPE* type) const {
        if (!IsValidMediaType(type)) return false;
        const AM_MEDIA_TYPE* selected = m_reconnectType ? m_reconnectType :
            (m_formatExplicit ? &m_mt : nullptr);
        if (!selected) return true;
        const auto& want = *reinterpret_cast<const VIDEOINFOHEADER*>(selected->pbFormat);
        const auto& got = *reinterpret_cast<const VIDEOINFOHEADER*>(type->pbFormat);
        return got.bmiHeader.biWidth == want.bmiHeader.biWidth &&
               got.bmiHeader.biHeight == want.bmiHeader.biHeight &&
               (!got.AvgTimePerFrame || got.AvgTimePerFrame == want.AvgTimePerFrame);
    }

    // Takes ownership of the format block. Caller holds m_cs.
    void AdoptFormat(AM_MEDIA_TYPE& type) {
        FreeMediaType(&m_mt);
        m_mt = type;
        type = {};
        const auto& video = *reinterpret_cast<const VIDEOINFOHEADER*>(m_mt.pbFormat);
        m_width = video.bmiHeader.biWidth;
        m_height = video.bmiHeader.biHeight;
        m_frameInterval = video.AvgTimePerFrame;
        m_mtValid = true;
    }

    void EndConnect() {
        EnterCriticalSection(&m_cs);
        m_connecting = false;
        LeaveCriticalSection(&m_cs);
    }

public:
    CamBridgePin(CamBridgeFilter* filter)
        : m_ref(1), m_filter(filter), m_connected(nullptr), m_inputPin(nullptr),
          m_alloc(nullptr), m_width(1280), m_height(720), m_frameInterval(333333),
          m_accumulatedStreamTime(0), m_lastRtStart(-1), m_mtValid(false),
          m_formatExplicit(false), m_thread(nullptr), m_stopEvent(nullptr) {
        InitializeCriticalSection(&m_cs);
        InitializeConditionVariable(&m_stopped);
        ZeroMemory(&m_mt, sizeof(m_mt));
        m_mtValid = SUCCEEDED(FillVideoMediaType(&m_mt, m_width, m_height));
    }
    void ResetStreamTime() {
        EnterCriticalSection(&m_cs);
        m_accumulatedStreamTime = 0;
        m_lastRtStart = -1;
        LeaveCriticalSection(&m_cs);
    }
    bool HasValidDefaultMediaType() const { return m_mtValid && m_mt.pbFormat != nullptr; }
    ~CamBridgePin() {
        Disconnect();
        FreeMediaType(&m_mt);
        DeleteCriticalSection(&m_cs);
    }

    HRESULT StartStreaming() {
        EnterCriticalSection(&m_cs);
        HRESULT result = S_OK;
        if (m_stopping || m_disconnecting || m_connecting || m_reconnectPeer) {
            result = VFW_E_WRONG_STATE;
        } else if (!m_thread && m_connected && m_alloc) {
            m_stopEvent = CreateEventW(nullptr, TRUE, FALSE, nullptr);
            if (!m_stopEvent) {
                result = HRESULT_FROM_WIN32(GetLastError());
            } else {
                result = m_alloc->Commit();
                if (SUCCEEDED(result)) {
                    m_thread = CreateThread(nullptr, 0, ThreadProc, this, 0, nullptr);
                    if (!m_thread) {
                        result = HRESULT_FROM_WIN32(GetLastError());
                        m_alloc->Decommit();
                    }
                }
                if (!m_thread) {
                    CloseHandle(m_stopEvent);
                    m_stopEvent = nullptr;
                }
            }
        }
        LeaveCriticalSection(&m_cs);
        return result;
    }

    void StopStreaming() {
        EnterCriticalSection(&m_cs);
        while (m_stopping) SleepConditionVariableCS(&m_stopped, &m_cs, INFINITE);
        HANDLE thread = m_thread;
        if (!thread) {
            LeaveCriticalSection(&m_cs);
            return;
        }
        m_stopping = true;
        HANDLE stop = m_stopEvent;
        IPin* downstream = m_connected;
        IMemAllocator* allocator = m_alloc;
        LeaveCriticalSection(&m_cs);

        SetEvent(stop);
        const HRESULT flushed = downstream ? downstream->BeginFlush() : E_FAIL;
        if (allocator) allocator->Decommit();
        WaitForSingleObject(thread, INFINITE);
        if (downstream && SUCCEEDED(flushed)) downstream->EndFlush();

        EnterCriticalSection(&m_cs);
        CloseHandle(thread);
        CloseHandle(stop);
        m_thread = nullptr;
        m_stopEvent = nullptr;
        m_stopping = false;
        WakeAllConditionVariable(&m_stopped);
        LeaveCriticalSection(&m_cs);
    }

    HRESULT STDMETHODCALLTYPE QueryInterface(REFIID riid, void** ppv) override {
        if (!ppv) return E_POINTER;
        if (riid == IID_IUnknown || riid == IID_IPin) {
            *ppv = static_cast<IPin*>(this);
        } else if (riid == IID_IAMStreamConfig) {
            *ppv = static_cast<IAMStreamConfig*>(this);
        } else if (riid == IID_IKsPropertySet) {
            *ppv = static_cast<IKsPropertySet*>(this);
        } else if (riid == IID_IQualityControl) {
            *ppv = static_cast<IQualityControl*>(this);
        } else {
            *ppv = nullptr;
            return E_NOINTERFACE;
        }
        AddRef();
        return S_OK;
    }
    ULONG STDMETHODCALLTYPE AddRef() override;
    ULONG STDMETHODCALLTYPE Release() override;

    // IPin
    HRESULT STDMETHODCALLTYPE Connect(IPin* pReceivePin, const AM_MEDIA_TYPE* pmt) override {
        if (!pReceivePin) return E_POINTER;
        AM_MEDIA_TYPE chosen = {};
        EnterCriticalSection(&m_cs);
        HRESULT hr;
        if (m_connected) hr = VFW_E_ALREADY_CONNECTED;
        else if (m_connecting) hr = VFW_E_WRONG_STATE;
        else if (m_reconnectPeer && m_reconnectPeer != pReceivePin) hr = VFW_E_WRONG_STATE;
        else if (pmt && !AcceptsFormat(pmt)) hr = VFW_E_TYPE_NOT_ACCEPTED;
        else {
            const AM_MEDIA_TYPE* selected = m_reconnectType ? m_reconnectType : &m_mt;
            hr = CopyMediaType(&chosen, pmt ? pmt : selected);
            if (SUCCEEDED(hr)) {
                const auto& video = *reinterpret_cast<const VIDEOINFOHEADER*>(selected->pbFormat);
                NormalizeVideoFormat(chosen, m_formatExplicit || m_reconnectType ? video.AvgTimePerFrame : 333333);
                m_connecting = true;
            }
        }
        LeaveCriticalSection(&m_cs);
        if (FAILED(hr)) return hr;
        hr = pReceivePin->ReceiveConnection(this, &chosen);
        if (hr != S_OK) {
            FreeMediaType(&chosen);
            EndConnect();
            return FAILED(hr) ? hr : VFW_E_TYPE_NOT_ACCEPTED;
        }

        IMemInputPin* inputPin = nullptr;
        hr = pReceivePin->QueryInterface(IID_IMemInputPin, (void**)&inputPin);
        if (FAILED(hr) || !inputPin) {
            pReceivePin->Disconnect();
            FreeMediaType(&chosen);
            EndConnect();
            return VFW_E_NO_TRANSPORT;
        }

        IMemAllocator* alloc = nullptr;
        hr = inputPin->GetAllocator(&alloc);
        if (FAILED(hr) || !alloc) {
            hr = CoCreateInstance(CLSID_MemoryAllocator, nullptr, CLSCTX_INPROC_SERVER, IID_IMemAllocator, (void**)&alloc);
        }
        if (SUCCEEDED(hr) && alloc) {
            ALLOCATOR_PROPERTIES req = {}, actual = {};
            req.cBuffers = 2;
            req.cbBuffer = chosen.lSampleSize;
            req.cbAlign = 1;
            req.cbPrefix = 0;
            hr = alloc->SetProperties(&req, &actual);
            if (SUCCEEDED(hr) && actual.cbBuffer < req.cbBuffer) hr = VFW_E_BUFFER_OVERFLOW;
            if (SUCCEEDED(hr)) hr = inputPin->NotifyAllocator(alloc, FALSE);
            if (FAILED(hr)) {
                alloc->Release();
                inputPin->Release();
                pReceivePin->Disconnect();
                FreeMediaType(&chosen);
                EndConnect();
                return hr;
            }
        } else {
            inputPin->Release();
            pReceivePin->Disconnect();
            FreeMediaType(&chosen);
            EndConnect();
            return E_OUTOFMEMORY;
        }

        EnterCriticalSection(&m_cs);
        m_connecting = false;
        AdoptFormat(chosen);
        m_connected = pReceivePin;
        m_connected->AddRef();
        m_inputPin = inputPin;
        m_alloc = alloc;
        LeaveCriticalSection(&m_cs);
        return S_OK;
    }

    HRESULT STDMETHODCALLTYPE ReceiveConnection(IPin*, const AM_MEDIA_TYPE*) override { return E_UNEXPECTED; }
    HRESULT STDMETHODCALLTYPE Disconnect() override {
        EnterCriticalSection(&m_cs);
        if (m_disconnecting) {
            LeaveCriticalSection(&m_cs);
            return VFW_E_WRONG_STATE;
        }
        m_disconnecting = true;
        LeaveCriticalSection(&m_cs);
        StopStreaming();
        // Detach under the lock, but Release outside it: a downstream
        // object's final Release must never run (and potentially reenter
        // this pin) while we hold the non-reentrant m_cs.
        IMemAllocator* alloc = nullptr;
        IMemInputPin* inputPin = nullptr;
        IPin* connected = nullptr;
        EnterCriticalSection(&m_cs);
        alloc = m_alloc; m_alloc = nullptr;
        inputPin = m_inputPin; m_inputPin = nullptr;
        connected = m_connected; m_connected = nullptr;
        m_disconnecting = false;
        LeaveCriticalSection(&m_cs);
        if (alloc) alloc->Release();
        if (inputPin) inputPin->Release();
        if (connected) connected->Release();
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE ConnectedTo(IPin** pp) override {
        if (!pp) return E_POINTER;
        EnterCriticalSection(&m_cs);
        *pp = m_connected;
        if (*pp) (*pp)->AddRef();
        LeaveCriticalSection(&m_cs);
        return *pp ? S_OK : VFW_E_NOT_CONNECTED;
    }
    HRESULT STDMETHODCALLTYPE ConnectionMediaType(AM_MEDIA_TYPE* pmt) override {
        if (!pmt) return E_POINTER;
        EnterCriticalSection(&m_cs);
        HRESULT hr = m_connected ? CopyMediaType(pmt, &m_mt) : VFW_E_NOT_CONNECTED;
        LeaveCriticalSection(&m_cs);
        return hr;
    }
    HRESULT STDMETHODCALLTYPE QueryPinInfo(PIN_INFO* pInfo) override;
    HRESULT STDMETHODCALLTYPE QueryDirection(PIN_DIRECTION* pDir) override {
        if (!pDir) return E_POINTER;
        *pDir = PINDIR_OUTPUT;
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE QueryId(LPWSTR* Id) override {
        if (!Id) return E_POINTER;
        *Id = (LPWSTR)CoTaskMemAlloc(16);
        if (!*Id) return E_OUTOFMEMORY;
        wcscpy_s(*Id, 8, L"Capture");
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE QueryAccept(const AM_MEDIA_TYPE* pmt) override {
        EnterCriticalSection(&m_cs);
        bool accepted = AcceptsFormat(pmt);
        LeaveCriticalSection(&m_cs);
        return accepted ? S_OK : S_FALSE;
    }
    HRESULT STDMETHODCALLTYPE EnumMediaTypes(IEnumMediaTypes** ppEnum) override {
        if (!ppEnum) return E_POINTER;
        EnterCriticalSection(&m_cs);
        HRESULT hr;
        if (m_formatExplicit || m_reconnectType) {
            hr = EnumMediaTypesImpl::CreateSingle(m_reconnectType ? *m_reconnectType : m_mt, 0, ppEnum);
        } else {
            *ppEnum = new (std::nothrow) EnumMediaTypesImpl(kDefaultCaps, 4);
            hr = *ppEnum ? S_OK : E_OUTOFMEMORY;
        }
        LeaveCriticalSection(&m_cs);
        return hr;
    }
    HRESULT STDMETHODCALLTYPE QueryInternalConnections(IPin**, ULONG*) override { return E_NOTIMPL; }
    HRESULT STDMETHODCALLTYPE EndOfStream() override { return S_OK; }
    HRESULT STDMETHODCALLTYPE BeginFlush() override { return S_OK; }
    HRESULT STDMETHODCALLTYPE EndFlush() override { return S_OK; }
    HRESULT STDMETHODCALLTYPE NewSegment(REFERENCE_TIME, REFERENCE_TIME, double) override { return S_OK; }

    // IAMStreamConfig
    HRESULT STDMETHODCALLTYPE SetFormat(AM_MEDIA_TYPE* pmt) override;
    HRESULT STDMETHODCALLTYPE GetFormat(AM_MEDIA_TYPE** ppmt) override {
        if (!ppmt) return E_POINTER;
        *ppmt = (AM_MEDIA_TYPE*)CoTaskMemAlloc(sizeof(AM_MEDIA_TYPE));
        if (!*ppmt) return E_OUTOFMEMORY;
        EnterCriticalSection(&m_cs);
        HRESULT hr = CopyMediaType(*ppmt, &m_mt);
        LeaveCriticalSection(&m_cs);
        if (FAILED(hr)) {
            CoTaskMemFree(*ppmt);
            *ppmt = nullptr;
        }
        return hr;
    }
    HRESULT STDMETHODCALLTYPE GetNumberOfCapabilities(int* piCount, int* piSize) override {
        if (!piCount || !piSize) return E_POINTER;
        *piCount = 4;
        *piSize = sizeof(VIDEO_STREAM_CONFIG_CAPS);
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE GetStreamCaps(int iIndex, AM_MEDIA_TYPE** ppmt, BYTE* pSCC) override {
        if (iIndex < 0 || iIndex >= 4) return S_FALSE;
        if (!ppmt || !pSCC) return E_POINTER;
        uint32_t w = kDefaultCaps[iIndex].w;
        uint32_t h = kDefaultCaps[iIndex].h;
        *ppmt = (AM_MEDIA_TYPE*)CoTaskMemAlloc(sizeof(AM_MEDIA_TYPE));
        if (!*ppmt) return E_OUTOFMEMORY;
        if (FAILED(FillVideoMediaType(*ppmt, w, h))) {
            CoTaskMemFree(*ppmt);
            *ppmt = nullptr;
            return E_OUTOFMEMORY;
        }

        VIDEO_STREAM_CONFIG_CAPS* scc = (VIDEO_STREAM_CONFIG_CAPS*)pSCC;
        ZeroMemory(scc, sizeof(*scc));
        scc->guid = FORMAT_VideoInfo;
        scc->VideoStandard = AnalogVideo_None;
        scc->InputSize.cx = (LONG)w;
        scc->InputSize.cy = (LONG)h;
        scc->MinCroppingSize = scc->MaxCroppingSize = scc->InputSize;
        scc->CropGranularityX = scc->CropGranularityY = 1;
        scc->MinOutputSize = scc->MaxOutputSize = scc->InputSize;
        scc->OutputGranularityX = scc->OutputGranularityY = 1;
        scc->MinFrameInterval = 166666;
        scc->MaxFrameInterval = 10000000;
        scc->MinBitsPerSecond = (DWORD)(w * h * 3 * 8);
        const uint64_t maxBitRate = (uint64_t)w * h * 3 * 8 * 60;
        scc->MaxBitsPerSecond = maxBitRate > INT32_MAX ? INT32_MAX : (LONG)maxBitRate;
        return S_OK;
    }

    // IKsPropertySet
    HRESULT STDMETHODCALLTYPE Set(REFGUID, DWORD, LPVOID, DWORD, LPVOID, DWORD) override { return E_NOTIMPL; }
    HRESULT STDMETHODCALLTYPE Get(REFGUID guidPropSet, DWORD dwPropID, LPVOID, DWORD, LPVOID pPropData, DWORD cbPropData, DWORD* pcbReturned) override {
        if (guidPropSet != AMPROPSETID_Pin || dwPropID != AMPROPERTY_PIN_CATEGORY) return E_PROP_SET_UNSUPPORTED;
        if (!pPropData || cbPropData < sizeof(GUID)) return E_POINTER;
        *(GUID*)pPropData = PIN_CATEGORY_CAPTURE;
        if (pcbReturned) *pcbReturned = sizeof(GUID);
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE QuerySupported(REFGUID guidPropSet, DWORD dwPropID, DWORD* pTypeSupport) override {
        if (guidPropSet != AMPROPSETID_Pin || dwPropID != AMPROPERTY_PIN_CATEGORY) return E_PROP_SET_UNSUPPORTED;
        if (pTypeSupport) *pTypeSupport = KSPROPERTY_SUPPORT_GET;
        return S_OK;
    }

    // IQualityControl
    HRESULT STDMETHODCALLTYPE Notify(IBaseFilter*, Quality) override { return E_NOTIMPL; }
    HRESULT STDMETHODCALLTYPE SetSink(IQualityControl*) override { return S_OK; }
};

class EnumPinsImpl : public IEnumPins {
    LONG m_ref;
    CamBridgePin* m_pin;
    ULONG m_idx;
public:
    EnumPinsImpl(CamBridgePin* pin, ULONG idx = 0) : m_ref(1), m_pin(pin), m_idx(idx) {
        m_pin->AddRef();
        InterlockedIncrement(&g_dllRefs);
    }
    ~EnumPinsImpl() {
        m_pin->Release();
        InterlockedDecrement(&g_dllRefs);
    }
    HRESULT STDMETHODCALLTYPE QueryInterface(REFIID riid, void** ppv) override {
        if (!ppv) return E_POINTER;
        if (riid == IID_IUnknown || riid == IID_IEnumPins) {
            *ppv = static_cast<IEnumPins*>(this);
            AddRef();
            return S_OK;
        }
        *ppv = nullptr;
        return E_NOINTERFACE;
    }
    ULONG STDMETHODCALLTYPE AddRef() override { return InterlockedIncrement(&m_ref); }
    ULONG STDMETHODCALLTYPE Release() override {
        LONG r = InterlockedDecrement(&m_ref);
        if (r == 0) delete this;
        return r;
    }
    HRESULT STDMETHODCALLTYPE Next(ULONG c, IPin** pp, ULONG* fetched) override {
        if (!pp) return E_POINTER;
        ULONG n = 0;
        if (c > 0 && m_idx == 0) {
            pp[0] = m_pin;
            m_pin->AddRef();
            m_idx = 1;
            n = 1;
        }
        if (fetched) *fetched = n;
        return (n == c) ? S_OK : S_FALSE;
    }
    HRESULT STDMETHODCALLTYPE Skip(ULONG c) override {
        const ULONG remaining = m_idx < 1 ? 1 - m_idx : 0;
        const ULONG skipped = c < remaining ? c : remaining;
        m_idx += skipped;
        return (skipped == c) ? S_OK : S_FALSE;
    }
    HRESULT STDMETHODCALLTYPE Reset() override { m_idx = 0; return S_OK; }
    HRESULT STDMETHODCALLTYPE Clone(IEnumPins** pp) override {
        if (!pp) return E_POINTER;
        *pp = new (std::nothrow) EnumPinsImpl(m_pin, m_idx);
        return *pp ? S_OK : E_OUTOFMEMORY;
    }
};

class CamBridgeFilter : public IBaseFilter, public IAMFilterMiscFlags {
    LONG m_ref;
    std::atomic<FILTER_STATE> m_state;
    IFilterGraph* m_graph;
    IReferenceClock* m_clock;
    REFERENCE_TIME m_tStart;
    CRITICAL_SECTION m_clockCs;
    CamBridgePin* m_pin;
    WCHAR m_name[128];
public:
    CamBridgeFilter()
        : m_ref(1), m_state(State_Stopped), m_graph(nullptr), m_clock(nullptr), m_tStart(0) {
        m_name[0] = 0;
        InitializeCriticalSection(&m_clockCs);
        m_pin = new (std::nothrow) CamBridgePin(this);
        InterlockedIncrement(&g_dllRefs);
    }
    bool IsInitialized() const { return m_pin && m_pin->HasValidDefaultMediaType(); }
    ~CamBridgeFilter() {
        delete m_pin;
        if (m_clock) m_clock->Release();
        DeleteCriticalSection(&m_clockCs);
        InterlockedDecrement(&g_dllRefs);
    }

    HRESULT STDMETHODCALLTYPE QueryInterface(REFIID riid, void** ppv) override {
        if (!ppv) return E_POINTER;
        if (riid == IID_IUnknown || riid == IID_IPersist || riid == IID_IMediaFilter || riid == IID_IBaseFilter) {
            *ppv = static_cast<IBaseFilter*>(this);
        } else if (riid == IID_IAMFilterMiscFlags) {
            *ppv = static_cast<IAMFilterMiscFlags*>(this);
        } else {
            *ppv = nullptr;
            return E_NOINTERFACE;
        }
        AddRef();
        return S_OK;
    }
    ULONG STDMETHODCALLTYPE AddRef() override { return InterlockedIncrement(&m_ref); }
    ULONG STDMETHODCALLTYPE Release() override {
        LONG r = InterlockedDecrement(&m_ref);
        if (r == 0) delete this;
        return r;
    }

    // IPersist
    HRESULT STDMETHODCALLTYPE GetClassID(CLSID* pClsID) override {
        if (!pClsID) return E_POINTER;
        *pClsID = CLSID_CamBridgeVCam;
        return S_OK;
    }

    // IMediaFilter
    HRESULT STDMETHODCALLTYPE Stop() override {
        m_state = State_Stopped;
        m_pin->StopStreaming();
        m_pin->ResetStreamTime();
        return S_OK;
    }
    bool IsStopped() const { return m_state == State_Stopped; }
    HRESULT STDMETHODCALLTYPE Pause() override {
        if (m_state == State_Running) {
            m_pin->StopStreaming();
        }
        m_state = State_Paused;
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE Run(REFERENCE_TIME tStart) override {
        EnterCriticalSection(&m_clockCs);
        m_tStart = tStart;
        LeaveCriticalSection(&m_clockCs);
        HRESULT hr = m_pin->StartStreaming();
        if (SUCCEEDED(hr)) m_state = State_Running;
        return hr;
    }
    HRESULT STDMETHODCALLTYPE GetState(DWORD, FILTER_STATE* State) override {
        if (!State) return E_POINTER;
        *State = m_state;
        return (*State == State_Paused) ? VFW_S_CANT_CUE : S_OK;
    }
    HRESULT STDMETHODCALLTYPE SetSyncSource(IReferenceClock* pClock) override {
        if (pClock) pClock->AddRef();
        EnterCriticalSection(&m_clockCs);
        IReferenceClock* prev = m_clock;
        m_clock = pClock;
        LeaveCriticalSection(&m_clockCs);
        if (prev) prev->Release();
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE GetSyncSource(IReferenceClock** ppClock) override {
        if (!ppClock) return E_POINTER;
        EnterCriticalSection(&m_clockCs);
        *ppClock = m_clock;
        if (m_clock) m_clock->AddRef();
        LeaveCriticalSection(&m_clockCs);
        return S_OK;
    }
    HRESULT GetStreamTime(REFERENCE_TIME* pTime) {
        if (!pTime) return E_POINTER;
        EnterCriticalSection(&m_clockCs);
        IReferenceClock* clock = m_clock;
        if (clock) clock->AddRef();
        REFERENCE_TIME tStart = m_tStart;
        LeaveCriticalSection(&m_clockCs);
        if (!clock) return VFW_E_NO_CLOCK;
        REFERENCE_TIME now = 0;
        HRESULT hr = clock->GetTime(&now);
        clock->Release();
        if (SUCCEEDED(hr)) {
            *pTime = (now > tStart) ? (now - tStart) : 0;
        }
        return hr;
    }

    // IBaseFilter
    HRESULT STDMETHODCALLTYPE EnumPins(IEnumPins** ppEnum) override {
        if (!ppEnum) return E_POINTER;
        if (!m_pin) return E_OUTOFMEMORY;
        *ppEnum = new (std::nothrow) EnumPinsImpl(m_pin);
        return *ppEnum ? S_OK : E_OUTOFMEMORY;
    }
    HRESULT STDMETHODCALLTYPE FindPin(LPCWSTR Id, IPin** ppPin) override {
        if (!ppPin) return E_POINTER;
        if (Id && wcscmp(Id, L"Capture") == 0) {
            *ppPin = m_pin;
            m_pin->AddRef();
            return S_OK;
        }
        *ppPin = nullptr;
        return VFW_E_NOT_FOUND;
    }
    HRESULT STDMETHODCALLTYPE QueryFilterInfo(FILTER_INFO* pInfo) override {
        if (!pInfo) return E_POINTER;
        EnterCriticalSection(&m_clockCs);
        wcscpy_s(pInfo->achName, m_name);
        pInfo->pGraph = m_graph;
        if (m_graph) m_graph->AddRef();
        LeaveCriticalSection(&m_clockCs);
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE JoinFilterGraph(IFilterGraph* pGraph, LPCWSTR pName) override {
        EnterCriticalSection(&m_clockCs);
        m_graph = pGraph;
        if (pName) wcsncpy_s(m_name, pName, _TRUNCATE);
        else m_name[0] = 0;
        LeaveCriticalSection(&m_clockCs);
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE QueryVendorInfo(LPWSTR* pVendorInfo) override {
        if (!pVendorInfo) return E_POINTER;
        *pVendorInfo = (LPWSTR)CoTaskMemAlloc(20);
        if (!*pVendorInfo) return E_OUTOFMEMORY;
        wcscpy_s(*pVendorInfo, 10, L"CamBridge");
        return S_OK;
    }

    // IAMFilterMiscFlags
    ULONG STDMETHODCALLTYPE GetMiscFlags() override { return AM_FILTER_MISC_FLAGS_IS_SOURCE; }
};

ULONG STDMETHODCALLTYPE CamBridgePin::AddRef() { return m_filter->AddRef(); }
ULONG STDMETHODCALLTYPE CamBridgePin::Release() { return m_filter->Release(); }
HRESULT STDMETHODCALLTYPE CamBridgePin::QueryPinInfo(PIN_INFO* pInfo) {
    if (!pInfo) return E_POINTER;
    pInfo->pFilter = m_filter;
    m_filter->AddRef();
    pInfo->dir = PINDIR_OUTPUT;
    wcscpy_s(pInfo->achName, L"Capture");
    return S_OK;
}

HRESULT STDMETHODCALLTYPE CamBridgePin::SetFormat(AM_MEDIA_TYPE* pmt) {
    if (!pmt) return E_POINTER;
    if (!IsValidMediaType(pmt)) return VFW_E_INVALIDMEDIATYPE;

    AM_MEDIA_TYPE next = {};
    HRESULT hr = CopyMediaType(&next, pmt);
    if (FAILED(hr)) return hr;

    EnterCriticalSection(&m_cs);
    if (m_reconnectPeer || m_connecting || !m_filter->IsStopped() || m_thread || m_stopping || m_disconnecting) {
        LeaveCriticalSection(&m_cs);
        FreeMediaType(&next);
        return VFW_E_NOT_STOPPED;
    }
    NormalizeVideoFormat(next, 333333);
    if (!m_connected) {
        AdoptFormat(next);
        m_formatExplicit = true;
        LeaveCriticalSection(&m_cs);
        return S_OK;
    }

    AM_MEDIA_TYPE previous = {};
    hr = CopyMediaType(&previous, &m_mt);
    if (FAILED(hr)) {
        LeaveCriticalSection(&m_cs);
        FreeMediaType(&next);
        return hr;
    }
    IPin* peer = m_connected;
    peer->AddRef();
    m_reconnectPeer = peer;
    LeaveCriticalSection(&m_cs);

    FILTER_INFO info = {};
    hr = m_filter->QueryFilterInfo(&info);
    if (SUCCEEDED(hr) && !info.pGraph) hr = VFW_E_NOT_IN_GRAPH;
    if (SUCCEEDED(hr)) {
        hr = peer->QueryAccept(&next);
        if (SUCCEEDED(hr) && hr != S_OK) hr = VFW_E_INVALIDMEDIATYPE;
    }
    if (hr == S_OK) {
        EnterCriticalSection(&m_cs);
        m_reconnectType = &next;
        LeaveCriticalSection(&m_cs);
        // Both ends must be detached. ConnectDirect completes negotiation before
        // returning, so allocator failures can be reported and the old link restored.
        hr = info.pGraph->Disconnect(peer);
        if (SUCCEEDED(hr)) {
            hr = info.pGraph->Disconnect(this);
            if (SUCCEEDED(hr)) hr = info.pGraph->ConnectDirect(this, peer, &next);
            if (hr != S_OK) {
                HRESULT failure = FAILED(hr) ? hr : VFW_E_CANNOT_CONNECT;
                EnterCriticalSection(&m_cs);
                m_reconnectType = &previous;
                LeaveCriticalSection(&m_cs);
                HRESULT restore = info.pGraph->Disconnect(this);
                if (SUCCEEDED(restore)) restore = info.pGraph->Disconnect(peer);
                if (SUCCEEDED(restore)) restore = info.pGraph->ConnectDirect(this, peer, &previous);
                hr = restore == S_OK ? failure : VFW_E_CANNOT_CONNECT;
            }
        }
    }
    EnterCriticalSection(&m_cs);
    if (hr == S_OK) m_formatExplicit = true;
    m_reconnectType = nullptr;
    m_reconnectPeer = nullptr;
    LeaveCriticalSection(&m_cs);
    if (info.pGraph) info.pGraph->Release();
    peer->Release();
    FreeMediaType(&previous);
    FreeMediaType(&next);
    if (SUCCEEDED(hr) && hr != S_OK) return VFW_E_CANNOT_CONNECT;
    return hr;
}

DWORD CamBridgePin::StreamLoop(HANDLE stopEvent) {
    HANDLE mapping = nullptr, mutex = nullptr;
    const uint8_t* view = nullptr;
    std::unique_ptr<uint8_t[]> snapshot(new (std::nothrow) uint8_t[kMaxBytes]);
    if (!snapshot) return ERROR_OUTOFMEMORY;
    uint32_t sw = 0, sh = 0;
    const REFERENCE_TIME rtStep = m_frameInterval > 0 ? m_frameInterval : 333333;
    REFERENCE_TIME baseStreamTime = m_accumulatedStreamTime;
    REFERENCE_TIME lastRtStart = m_lastRtStart;
    const uint32_t w = m_width, h = m_height;
    const LONG need = (LONG)(BgrStride(w) * h);

    LARGE_INTEGER qpcFreq = {}, startTick = {}, nextTick = {};
    QueryPerformanceFrequency(&qpcFreq);
    QueryPerformanceCounter(&startTick);
    const LONGLONG stepTicks = qpcFreq.QuadPart > 0
        ? (qpcFreq.QuadPart / 10000000LL) * rtStep +
          ((qpcFreq.QuadPart % 10000000LL) * rtStep) / 10000000LL
        : 0;
    nextTick = startTick;
    LARGE_INTEGER firstFallbackTick = {};
    bool fallbackStarted = false;

    for (;;) {
        LARGE_INTEGER now = {};
        QueryPerformanceCounter(&now);
        DWORD waitMs = 0;
        if (now.QuadPart < nextTick.QuadPart && qpcFreq.QuadPart > 0) {
            LONGLONG remMs = ((nextTick.QuadPart - now.QuadPart) * 1000) / qpcFreq.QuadPart;
            waitMs = (DWORD)(remMs > 0 ? remMs : 1);
        }
        if (WaitForSingleObject(stopEvent, waitMs) != WAIT_TIMEOUT) {
            break;
        }
        QueryPerformanceCounter(&now);
        nextTick.QuadPart += stepTicks;
        if (now.QuadPart > nextTick.QuadPart + stepTicks) {
            // Avoid a burst of catch-up frames after a slow downstream consumer stalls.
            nextTick.QuadPart = now.QuadPart;
        }

        if (!mutex) {
            mutex = OpenMutexW(SYNCHRONIZE | MUTEX_MODIFY_STATE, FALSE, kFrameMutex);
        }
        if (!view) {
            mapping = OpenFileMappingW(FILE_MAP_READ, FALSE, kShmName);
            if (mapping) {
                view = static_cast<const uint8_t*>(MapViewOfFile(
                    mapping, FILE_MAP_READ, 0, 0, sizeof(SharedHeader) + kMaxBytes));
                if (!view) { CloseHandle(mapping); mapping = nullptr; }
            }
        }

        if (mutex && view) {
            const DWORD acquired = WaitForSingleObject(mutex, 2);
            if (acquired == WAIT_OBJECT_0 || acquired == WAIT_ABANDONED) {
                HANDLE publisher = OpenMutexW(SYNCHRONIZE, FALSE, kPublisher);
                const auto* hdr = reinterpret_cast<const SharedHeader*>(view);
                sw = sh = 0;
                if (publisher && acquired == WAIT_OBJECT_0 && hdr->magic == kMagic &&
                    hdr->version == kVersion && hdr->active && hdr->width && hdr->height &&
                    (uint64_t)hdr->width * hdr->height <= kMaxBytes / 3) {
                    sw = hdr->width;
                    sh = hdr->height;
                    CopyMemory(snapshot.get(), view + sizeof(SharedHeader), (size_t)sw * sh * 3);
                }
                if (publisher) CloseHandle(publisher);
                ReleaseMutex(mutex);
            }
        }

        IMediaSample* sample = nullptr;
        if (FAILED(m_alloc->GetBuffer(&sample, nullptr, nullptr, 0)) || !sample) continue;
        if (WaitForSingleObject(stopEvent, 0) != WAIT_TIMEOUT) {
            sample->Release();
            break;
        }

        BYTE* dst = nullptr;
        if (SUCCEEDED(sample->GetPointer(&dst)) && dst && sample->GetSize() >= need) {
            if (sw && sh) {
                ScaleBgr24(snapshot.get(), sw, sh, dst, w, h);
            } else {
                ZeroMemory(dst, need);
            }
            sample->SetActualDataLength(need);

            REFERENCE_TIME rtStart = 0;
            const bool usingGraphClock = SUCCEEDED(m_filter->GetStreamTime(&rtStart));
            if (!usingGraphClock) {
                LARGE_INTEGER captureTick = {};
                QueryPerformanceCounter(&captureTick);
                if (qpcFreq.QuadPart > 0) {
                    if (!fallbackStarted) {
                        firstFallbackTick = captureTick;
                        fallbackStarted = true;
                    }
                    const LONGLONG elapsed = captureTick.QuadPart - firstFallbackTick.QuadPart;
                    const LONGLONG secs = elapsed / qpcFreq.QuadPart;
                    const LONGLONG rem = elapsed % qpcFreq.QuadPart;
                    rtStart = baseStreamTime +
                        (REFERENCE_TIME)(secs * 10000000LL + (rem * 10000000LL) / qpcFreq.QuadPart);
                } else {
                    rtStart = baseStreamTime;
                }
            }
            if (rtStart <= lastRtStart) {
                rtStart = lastRtStart + 1;
            }
            REFERENCE_TIME rtEnd = rtStart + rtStep;
            sample->SetTime(&rtStart, &rtEnd);
            sample->SetSyncPoint(TRUE);
            if (m_inputPin->Receive(sample) == S_OK) {
                lastRtStart = rtStart;
                m_accumulatedStreamTime = rtEnd;
                if (usingGraphClock) {
                    // If the graph clock goes away, continue at the last delivered end.
                    baseStreamTime = rtEnd;
                    fallbackStarted = false;
                }
            }
        }
        sample->Release();
    }

    m_lastRtStart = lastRtStart;
    if (view) UnmapViewOfFile(view);
    if (mapping) CloseHandle(mapping);
    if (mutex) CloseHandle(mutex);
    return 0;
}

class ClassFactoryImpl : public IClassFactory {
    LONG m_ref;
public:
    ClassFactoryImpl() : m_ref(1) { InterlockedIncrement(&g_dllRefs); }
    ~ClassFactoryImpl() { InterlockedDecrement(&g_dllRefs); }
    HRESULT STDMETHODCALLTYPE QueryInterface(REFIID riid, void** ppv) override {
        if (!ppv) return E_POINTER;
        if (riid == IID_IUnknown || riid == IID_IClassFactory) {
            *ppv = static_cast<IClassFactory*>(this);
            AddRef();
            return S_OK;
        }
        *ppv = nullptr;
        return E_NOINTERFACE;
    }
    ULONG STDMETHODCALLTYPE AddRef() override { return InterlockedIncrement(&m_ref); }
    ULONG STDMETHODCALLTYPE Release() override {
        LONG r = InterlockedDecrement(&m_ref);
        if (r == 0) delete this;
        return r;
    }
    HRESULT STDMETHODCALLTYPE CreateInstance(IUnknown* outer, REFIID riid, void** ppv) override {
        if (!ppv) return E_POINTER;
        if (outer) return CLASS_E_NOAGGREGATION;
        CamBridgeFilter* f = new (std::nothrow) CamBridgeFilter();
        if (!f || !f->IsInitialized()) {
            if (f) f->Release();
            return E_OUTOFMEMORY;
        }
        HRESULT hr = f->QueryInterface(riid, ppv);
        f->Release();
        return hr;
    }
    HRESULT STDMETHODCALLTYPE LockServer(BOOL lock) override {
        if (lock) InterlockedIncrement(&g_dllRefs);
        else InterlockedDecrement(&g_dllRefs);
        return S_OK;
    }
};

extern "C" BOOL WINAPI DllMain(HINSTANCE hInst, DWORD reason, LPVOID) {
    if (reason == DLL_PROCESS_ATTACH) {
        g_hModule = hInst;
        DisableThreadLibraryCalls(hInst);
    }
    return TRUE;
}

STDAPI DllCanUnloadNow() {
    return (g_dllRefs == 0) ? S_OK : S_FALSE;
}

STDAPI DllGetClassObject(REFCLSID rclsid, REFIID riid, void** ppv) {
    if (rclsid != CLSID_CamBridgeVCam) return CLASS_E_CLASSNOTAVAILABLE;
    ClassFactoryImpl* cf = new (std::nothrow) ClassFactoryImpl();
    if (!cf) return E_OUTOFMEMORY;
    HRESULT hr = cf->QueryInterface(riid, ppv);
    cf->Release();
    return hr;
}

static const wchar_t kClassKey[] =
    L"Software\\Classes\\CLSID\\{7B4C1D90-6E2A-4A5B-9C3E-1F2A3B4C5D6E}";
static const wchar_t kServerKey[] =
    L"Software\\Classes\\CLSID\\{7B4C1D90-6E2A-4A5B-9C3E-1F2A3B4C5D6E}\\InprocServer32";
static const wchar_t kCameraKey[] =
    L"Software\\Classes\\CLSID\\{860BB310-5D01-11d0-BD3B-00A0C911CE86}\\Instance\\{7B4C1D90-6E2A-4A5B-9C3E-1F2A3B4C5D6E}";

struct RegistryKey {
    const wchar_t* path;
    HKEY handle = nullptr;
    bool created = false;

    LONG Open() {
        DWORD disposition = 0;
        LONG rc = RegCreateKeyExW(HKEY_CURRENT_USER, path, 0, nullptr, 0,
            KEY_QUERY_VALUE | KEY_SET_VALUE, nullptr, &handle, &disposition);
        created = rc == ERROR_SUCCESS && disposition == REG_CREATED_NEW_KEY;
        return rc;
    }

    void Close(bool rollback) {
        if (handle) RegCloseKey(handle);
        if (rollback && created) RegDeleteKeyW(HKEY_CURRENT_USER, path);
    }
};

struct RegistryValue {
    HKEY key;
    const wchar_t* name;
    DWORD type;
    const BYTE* data;
    DWORD size;
    bool existed = false;
    bool written = false;
    DWORD oldType = 0;
    std::vector<BYTE> oldData = {};

    LONG Save() {
        DWORD bytes = 0;
        LONG rc = RegQueryValueExW(key, name, nullptr, &oldType, nullptr, &bytes);
        if (rc == ERROR_FILE_NOT_FOUND) return ERROR_SUCCESS;
        if (rc != ERROR_SUCCESS) return rc;
        existed = true;
        oldData.resize(bytes ? bytes : 1);
        rc = RegQueryValueExW(key, name, nullptr, &oldType, oldData.data(), &bytes);
        if (rc == ERROR_SUCCESS) oldData.resize(bytes);
        return rc;
    }

    LONG Write() {
        LONG rc = RegSetValueExW(key, name, 0, type, data, size);
        written = rc == ERROR_SUCCESS;
        if (!written) return rc;
        DWORD foundType = 0, foundSize = size;
        std::vector<BYTE> found(size);
        rc = RegQueryValueExW(key, name, nullptr, &foundType, found.data(), &foundSize);
        if (rc != ERROR_SUCCESS) return rc;
        return foundType == type && foundSize == size && memcmp(found.data(), data, size) == 0
            ? ERROR_SUCCESS : ERROR_INVALID_DATA;
    }

    void Restore() {
        if (!written) return;
        if (existed) {
            RegSetValueExW(key, name, 0, oldType, oldData.data(), (DWORD)oldData.size());
        } else {
            RegDeleteValueW(key, name);
        }
    }
};

static RegistryValue StringValue(HKEY key, const wchar_t* name, const wchar_t* data) {
    return { key, name, REG_SZ, reinterpret_cast<const BYTE*>(data),
             (DWORD)((wcslen(data) + 1) * sizeof(wchar_t)) };
}

static HRESULT WriteRegistration(const wchar_t* dllPath, const BYTE* filterData, DWORD size) {
    RegistryKey cls = { kClassKey }, server = { kServerKey }, camera = { kCameraKey };
    LONG rc = cls.Open();
    if (rc == ERROR_SUCCESS) rc = server.Open();
    if (rc == ERROR_SUCCESS) rc = camera.Open();
    if (rc == ERROR_SUCCESS) {
        // Update the server path last, after the category metadata is ready.
        RegistryValue changes[] = {
            StringValue(cls.handle, nullptr, kDevName),
            StringValue(camera.handle, L"FriendlyName", kDevName),
            StringValue(camera.handle, L"CLSID", kClsidStr),
            { camera.handle, L"FilterData", REG_BINARY, filterData, size },
            StringValue(server.handle, L"ThreadingModel", L"Both"),
            StringValue(server.handle, nullptr, dllPath),
        };
        try {
            for (auto& value : changes) {
                rc = value.Save();
                if (rc != ERROR_SUCCESS) break;
            }
            if (rc == ERROR_SUCCESS) {
                for (auto& value : changes) {
                    rc = value.Write();
                    if (rc != ERROR_SUCCESS) break;
                }
            }
        } catch (const std::bad_alloc&) {
            rc = ERROR_OUTOFMEMORY;
        }
        if (rc != ERROR_SUCCESS) {
            for (size_t i = sizeof(changes) / sizeof(changes[0]); i > 0; --i) {
                changes[i - 1].Restore();
            }
        }
    }
    const bool rollback = rc != ERROR_SUCCESS;
    camera.Close(rollback);
    server.Close(rollback);
    cls.Close(rollback);
    return HRESULT_FROM_WIN32(rc);
}

STDAPI DllRegisterServer() {
    wchar_t dllPath[32768];
    const DWORD length = GetModuleFileNameW(g_hModule, dllPath, ARRAYSIZE(dllPath));
    if (!length) return HRESULT_FROM_WIN32(GetLastError());
    if (length >= ARRAYSIZE(dllPath)) return HRESULT_FROM_WIN32(ERROR_INSUFFICIENT_BUFFER);

    const HRESULT apartment = CoInitializeEx(nullptr, COINIT_APARTMENTTHREADED);
    if (FAILED(apartment) && apartment != RPC_E_CHANGED_MODE) return apartment;

    FilterDataSerializer* serializer = nullptr;
    HRESULT hr = CoCreateInstance(CLSID_FilterMapper2, nullptr, CLSCTX_INPROC_SERVER,
        kFilterDataSerializerIID, reinterpret_cast<void**>(&serializer));
    BYTE* data = nullptr;
    ULONG size = 0;
    if (SUCCEEDED(hr)) {
        REGPINTYPES type = { &MEDIATYPE_Video, &MEDIASUBTYPE_RGB24 };
        REGFILTERPINS2 pin = {};
        pin.dwFlags = REG_PINFLAG_B_OUTPUT;
        pin.cInstances = 1;
        pin.nMediaTypes = 1;
        pin.lpMediaType = &type;
        pin.clsPinCategory = &PIN_CATEGORY_CAPTURE;
        REGFILTER2 filter = {};
        filter.dwVersion = 2;
        filter.dwMerit = MERIT_DO_NOT_USE;
        filter.cPins2 = 1;
        filter.rgPins2 = &pin;
        hr = serializer->CreateFilterData(&filter, &data, &size);
        serializer->Release();
        if (SUCCEEDED(hr)) {
            hr = data && size ? WriteRegistration(dllPath, data, size) : E_UNEXPECTED;
        }
    }
    CoTaskMemFree(data);
    if (SUCCEEDED(apartment)) CoUninitialize();
    return hr;
}

STDAPI DllUnregisterServer() {
    LONG camera = RegDeleteTreeW(HKEY_CURRENT_USER, kCameraKey);
    LONG cls = RegDeleteTreeW(HKEY_CURRENT_USER, kClassKey);
    if (camera != ERROR_SUCCESS && camera != ERROR_FILE_NOT_FOUND) return HRESULT_FROM_WIN32(camera);
    if (cls != ERROR_SUCCESS && cls != ERROR_FILE_NOT_FOUND) return HRESULT_FROM_WIN32(cls);
    return S_OK;
}
