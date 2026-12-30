// AnyaWave DSP chain. Interleaved stereo float, 48 kHz typical. All filter maths in double.
// Control plane:  aw_dsp_reset_params / aw_dsp_set("key", v) ... / aw_dsp_commit      (key list: see Dsp::set)
// Data plane:     aw_dsp_timescale (variable-length pre-stage)  ->  aw_dsp_process (fixed frames, in place)
// No allocation inside process(); delay lines are allocated in commit() (control thread, under the Rust mutex).
#include <algorithm>
#include <cmath>
#include <cstdint>
#include <cstdlib>
#include <cstring>
#include <string>
#include <vector>
#if defined(__SSE__)
#include <emmintrin.h>
#include <xmmintrin.h>
#endif

namespace {

constexpr double kPi = 3.14159265358979323846;
inline double db2lin(double db) { return std::pow(10.0, db / 20.0); }
inline double lin2db(double x) { return 20.0 * std::log10(x < 1e-9 ? 1e-9 : x); }
template <class T> inline T clampv(T v, T lo, T hi) { return v < lo ? lo : (v > hi ? hi : v); }
// FTZ | DAZ (reverb/echo tails must not stall the CPU), restored when we leave so the calling thread is untouched
struct DenormalGuard {
#if defined(__SSE__)
    unsigned saved = _mm_getcsr();
    DenormalGuard() { _mm_setcsr(saved | 0x8040); }
    ~DenormalGuard() { _mm_setcsr(saved); }
#endif
};
// whole-string band number, -1 if it is not one ("3x" is not band 3)
inline int band_index(const std::string& s) {
    if (s.empty() || s.size() > 2 || s.find_first_not_of("0123456789") != std::string::npos) return -1;
    return std::atoi(s.c_str());
}

// ----------------------------------------------------------------------------- biquad (RBJ cookbook)
enum { BQ_PEAK = 0, BQ_LOWSHELF, BQ_HIGHSHELF, BQ_LOWPASS, BQ_HIGHPASS, BQ_BANDPASS, BQ_NOTCH, BQ_ALLPASS };

struct Biquad {
    double b0 = 1, b1 = 0, b2 = 0, a1 = 0, a2 = 0;
    double z1[2] = {0, 0}, z2[2] = {0, 0};
    void design(int type, double sr, double f, double gainDb, double q) {
        f = clampv(f, 5.0, sr * 0.49);
        q = std::max(q, 0.05);
        double w0 = 2 * kPi * f / sr, cw = std::cos(w0), sw = std::sin(w0), al = sw / (2 * q);
        double A = std::pow(10.0, gainDb / 40.0), sA = std::sqrt(A);
        double a0 = 1, B0 = 1, B1 = 0, B2 = 0, A1 = 0, A2 = 0;
        switch (type) {
        case BQ_PEAK:
            B0 = 1 + al * A; B1 = -2 * cw; B2 = 1 - al * A; a0 = 1 + al / A; A1 = -2 * cw; A2 = 1 - al / A; break;
        case BQ_LOWSHELF:
            B0 = A * ((A + 1) - (A - 1) * cw + 2 * sA * al); B1 = 2 * A * ((A - 1) - (A + 1) * cw);
            B2 = A * ((A + 1) - (A - 1) * cw - 2 * sA * al);
            a0 = (A + 1) + (A - 1) * cw + 2 * sA * al; A1 = -2 * ((A - 1) + (A + 1) * cw); A2 = (A + 1) + (A - 1) * cw - 2 * sA * al; break;
        case BQ_HIGHSHELF:
            B0 = A * ((A + 1) + (A - 1) * cw + 2 * sA * al); B1 = -2 * A * ((A - 1) + (A + 1) * cw);
            B2 = A * ((A + 1) + (A - 1) * cw - 2 * sA * al);
            a0 = (A + 1) - (A - 1) * cw + 2 * sA * al; A1 = 2 * ((A - 1) - (A + 1) * cw); A2 = (A + 1) - (A - 1) * cw - 2 * sA * al; break;
        case BQ_LOWPASS:
            B0 = (1 - cw) / 2; B1 = 1 - cw; B2 = (1 - cw) / 2; a0 = 1 + al; A1 = -2 * cw; A2 = 1 - al; break;
        case BQ_HIGHPASS:
            B0 = (1 + cw) / 2; B1 = -(1 + cw); B2 = (1 + cw) / 2; a0 = 1 + al; A1 = -2 * cw; A2 = 1 - al; break;
        case BQ_BANDPASS:
            B0 = al; B1 = 0; B2 = -al; a0 = 1 + al; A1 = -2 * cw; A2 = 1 - al; break;
        case BQ_NOTCH:
            B0 = 1; B1 = -2 * cw; B2 = 1; a0 = 1 + al; A1 = -2 * cw; A2 = 1 - al; break;
        default: // allpass
            B0 = 1 - al; B1 = -2 * cw; B2 = 1 + al; a0 = 1 + al; A1 = -2 * cw; A2 = 1 - al; break;
        }
        b0 = B0 / a0; b1 = B1 / a0; b2 = B2 / a0; a1 = A1 / a0; a2 = A2 / a0;
    }
    inline double run(int ch, double x) {      // transposed direct form II
        double y = b0 * x + z1[ch];
        z1[ch] = b1 * x - a1 * y + z2[ch];
        z2[ch] = b2 * x - a2 * y;
        return y;
    }
    void clear() { z1[0] = z1[1] = z2[0] = z2[1] = 0; }
};

// Lavalink graphic-EQ centre frequencies (15 bands)
constexpr double kGeqFreq[15] = {25, 40, 63, 100, 160, 250, 400, 630, 1000, 1600, 2500, 4000, 6300, 10000, 16000};
constexpr double kGeqQ = 2.14;          // ~2/3 octave
// Lavalink gain (-0.25 .. 1.0): -0.25 = muted, 0.25 = x2 (+6 dB)  =>  amplitude = 1 + 4g
inline double geqToDb(double g) { double a = 1.0 + 4.0 * g; return a <= 0.001 ? -60.0 : 20.0 * std::log10(a); }

constexpr int kEqBands = 32;
struct EqSpec { bool on = false; int type = BQ_PEAK; double f = 1000, gain = 0, q = 1.0; int mode = 0; };

// ----------------------------------------------------------------------------- parameters
struct Params {
    double preampDb = 0, volume = 1.0;
    double mix[4] = {1, 0, 0, 1};                 // ll lr rl rr  (Lavalink channelMix: L' = l*ll + r*rl ; R' = l*lr + r*rr)
    bool mono = false, swap = false, invL = false, invR = false;
    double balance = 0, width = 1.0;
    EqSpec eq[kEqBands];
    double geq[15] = {0};
    bool kOn = false; double kLevel = 1.0, kMono = 1.0, kBand = 220.0, kWidth = 100.0;
    double lpSmooth = 0;                           // >1 enables (Lavalink lowPass.smoothing)
    bool dOn = false; double dSinO = 0, dSinS = 1, dCosO = 0, dCosS = 1, dTanO = 0, dTanS = 1, dOff = 0, dScale = 1;
    double vibF = 0, vibD = 0, tremF = 0, tremD = 0, rotHz = 0;
    double echoMs = 0, echoFb = 0.4, echoMix = 0;
    double rvRoom = 0.5, rvDamp = 0.5, rvWet = 0, rvDry = 1.0, rvWidth = 1.0;
    bool cOn = false; double cThr = -18, cRatio = 3, cAtk = 10, cRel = 120, cMake = 0, cKnee = 6;
    int limOn = -1;                                // -1 auto (on whenever any filter is active), 0 off, 1 on
    double limCeil = -1.0, limRel = 80;          // -1 dB: headroom for Opus overshoot
    double tsSpeed = 1, tsPitch = 1, tsRate = 1;
};

// ----------------------------------------------------------------------------- reverb (Freeverb topology)
struct Comb {
    std::vector<float> buf; size_t idx = 0; float store = 0;
    void init(size_t n) { buf.assign(std::max<size_t>(n, 1), 0.f); idx = 0; store = 0; }
    inline float process(float in, float fb, float d1, float d2) {
        float out = buf[idx]; store = out * d2 + store * d1; buf[idx] = in + store * fb;
        if (++idx >= buf.size()) idx = 0;
        return out;
    }
};
struct Allpass {
    std::vector<float> buf; size_t idx = 0;
    void init(size_t n) { buf.assign(std::max<size_t>(n, 1), 0.f); idx = 0; }
    inline float process(float in) {
        float b = buf[idx]; float out = -in + b; buf[idx] = in + b * 0.5f;
        if (++idx >= buf.size()) idx = 0;
        return out;
    }
};
struct Reverb {
    bool ready = false; Comb cl[8], cr[8]; Allpass al[4], ar[4];
    void init(double sr) {
        const int ct[8] = {1116, 1188, 1277, 1356, 1422, 1491, 1557, 1617}, at[4] = {556, 441, 341, 225};
        double k = sr / 44100.0;
        for (int i = 0; i < 8; i++) { cl[i].init((size_t)std::lround(ct[i] * k)); cr[i].init((size_t)std::lround((ct[i] + 23) * k)); }
        for (int i = 0; i < 4; i++) { al[i].init((size_t)std::lround(at[i] * k)); ar[i].init((size_t)std::lround((at[i] + 23) * k)); }
        ready = true;
    }
    void clear() { if (!ready) return; for (auto& c : cl) { std::fill(c.buf.begin(), c.buf.end(), 0.f); c.store = 0; }
                   for (auto& c : cr) { std::fill(c.buf.begin(), c.buf.end(), 0.f); c.store = 0; }
                   for (auto& a : al) std::fill(a.buf.begin(), a.buf.end(), 0.f);
                   for (auto& a : ar) std::fill(a.buf.begin(), a.buf.end(), 0.f); }
};

// ----------------------------------------------------------------------------- time-scale / pitch (WSOLA + resampler)
// speed = tempo (pitch kept), pitch = pitch (tempo kept), rate = both.   Ts = speed/pitch,  r = pitch*rate
struct TimeScale {
    int ovl = 480, hop = 1440, seek = 720;   // 10 ms overlap, 30 ms hop, +-7.5 ms search (at 48 kHz)
    double Ts = 1.0, r = 1.0;
    std::vector<float> in;                   // interleaved stereo, absolute frame index of in[0] = base
    long long base = 0; double pos = 0; long long cont = 0; bool first = true;
    std::vector<float> w;                    // WSOLA output waiting for the resampler
    double rpos = 0;
    // windowed-sinc resampler: `half` input frames on each side, kPhases sub-positions. Built by design() (control thread).
    static constexpr int kPhases = 64;   // linear interpolation between rows; more rows only cost RAM
    int half = 0; double designedR = 0;
    std::vector<float> fir;                  // (kPhases + 1) rows of 2 * half taps

    static double bessel0(double x) {
        double sum = 1, term = 1;
        for (int k = 1; k < 40; k++) { term *= (x / (2 * k)) * (x / (2 * k)); sum += term; }
        return sum;
    }
    // cutoff follows the step: when r > 1 everything that would end up above Nyquist is removed first (no aliasing)
    void design() {
        if (std::fabs(r - 1.0) <= 1e-3) { if (designedR != 0) { std::vector<float>().swap(fir); designedR = 0; } return; }   // give the RAM back
        if (r == designedR) return;
        designedR = r;
        half = (int)std::ceil(32 * std::max(1.0, r));
        const double fc = 0.92 * std::min(1.0, 1.0 / r), beta = 8.0, norm = bessel0(beta);
        fir.assign((size_t)(kPhases + 1) * 2 * half, 0.f);
        for (int ph = 0; ph <= kPhases; ph++) {
            float* row = &fir[(size_t)ph * 2 * half];
            double sum = 0;
            for (int k = 0; k < 2 * half; k++) {
                const double x = (k - half + 1) - (double)ph / kPhases;
                const double u = x / half, a = kPi * fc * x;
                const double win = std::fabs(u) >= 1 ? 0.0 : bessel0(beta * std::sqrt(1 - u * u)) / norm;
                const double v = (std::fabs(a) < 1e-9 ? 1.0 : std::sin(a) / a) * fc * win;
                row[k] = (float)v; sum += v;
            }
            for (int k = 0; k < 2 * half; k++) row[k] = (float)(row[k] / sum);
        }
    }

    void configure(double sr) {
        double k = sr / 48000.0;
        ovl = (int)std::lround(480 * k); hop = (int)std::lround(1440 * k); seek = (int)std::lround(720 * k);
    }
    void reset() { in.clear(); w.clear(); base = 0; pos = 0; cont = 0; first = true; rpos = 0; }
    bool active() const { return std::fabs(Ts - 1.0) > 1e-3 || std::fabs(r - 1.0) > 1e-3; }

    inline float at(long long frame, int ch) const { return in[(size_t)(frame - base) * 2 + ch]; }

    std::vector<float> tmpl, dec[2];   // decimated mono: template, and search area for even / odd offsets

    // Same score as a plain double loop, but over contiguous arrays (SIMD) with a sliding energy sum.
    long long search(long long lo, long long hi, int n2) {
        auto mono = [&](long long f) { return at(f, 0) + at(f, 1); };
        tmpl.resize(n2);
        for (int j = 0; j < n2; j++) tmpl[j] = mono(cont + 2 * j);
        const long long span = hi - lo + 1;
        for (int par = 0; par < 2; par++) {
            const long long cnt = (span - par + 1) / 2 + n2;
            dec[par].resize((size_t)std::max<long long>(cnt, 0));
            for (long long j = 0; j < cnt; j++) {
                const long long f = lo + par + 2 * j;
                dec[par][(size_t)j] = f < base + (long long)(in.size() / 2) ? mono(f) : 0.f;
            }
        }
        double energy[2] = {1e-9, 1e-9};
        for (int par = 0; par < 2; par++)
            for (int j = 0; j < n2 && j < (int)dec[par].size(); j++) energy[par] += (double)dec[par][j] * dec[par][j];
        double bestScore = -1e300; long long best = lo;
        for (long long o = 0; o < span; o++) {
            const int par = (int)(o & 1); const size_t k = (size_t)(o / 2);
            const float* x = dec[par].data() + k;
            double c = dot(tmpl.data(), x, n2);
            double sc = c / std::sqrt(std::max(energy[par], 1e-9));
            if (sc > bestScore) { bestScore = sc; best = lo + o; }
            if (k + n2 < dec[par].size()) energy[par] += (double)x[n2] * x[n2] - (double)x[0] * x[0];
        }
        return best;
    }

    static double dot(const float* a, const float* b, int n) {
        int j = 0; double sum = 0;
#if defined(__SSE2__)
        __m128 acc0 = _mm_setzero_ps(), acc1 = _mm_setzero_ps();
        for (; j + 8 <= n; j += 8) {
            acc0 = _mm_add_ps(acc0, _mm_mul_ps(_mm_loadu_ps(a + j), _mm_loadu_ps(b + j)));
            acc1 = _mm_add_ps(acc1, _mm_mul_ps(_mm_loadu_ps(a + j + 4), _mm_loadu_ps(b + j + 4)));
        }
        float t[4]; _mm_storeu_ps(t, _mm_add_ps(acc0, acc1));
        sum = (double)t[0] + t[1] + t[2] + t[3];
#endif
        for (; j < n; j++) sum += (double)a[j] * b[j];
        return sum;
    }

    void wsola() {
        const double Ha = hop * Ts;
        const int D = seek / 2;
        for (;;) {
            long long avail = base + (long long)(in.size() / 2);
            if (first) {
                if (avail < base + hop + ovl) return;
                for (int i = 0; i < hop; i++) { w.push_back(at(base + i, 0)); w.push_back(at(base + i, 1)); }
                cont = base + hop; pos = (double)base + Ha; first = false;
                continue;
            }
            long long need = std::max<long long>((long long)pos + D + hop + ovl + 2, cont + ovl + 2);
            if (avail < need) return;
            long long lo = std::max<long long>((long long)pos - D, base), hi = (long long)pos + D;
            // search the offset whose overlap best matches the natural continuation (normalised correlation on decimated mono)
            const int n2 = ovl / 2;
            const long long bestStart = search(lo, hi, n2);
            long long st = bestStart;
            for (int k = 0; k < ovl; k++) {
                double wt = 0.5 - 0.5 * std::cos(kPi * (double)k / (double)ovl);
                for (int ch = 0; ch < 2; ch++)
                    w.push_back((float)(at(cont + k, ch) * (1.0 - wt) + at(st + k, ch) * wt));
            }
            for (int k = ovl; k < hop; k++) { w.push_back(at(st + k, 0)); w.push_back(at(st + k, 1)); }
            cont = st + hop; pos += Ha;
            // drop consumed input
            long long keep = std::min<long long>((long long)pos - D, cont) - 2;
            if (keep > base + 4096) { in.erase(in.begin(), in.begin() + (size_t)(keep - base) * 2); base = keep; }
        }
    }

    // resample w -> out at step r (band-limited)
    void resample(std::vector<float>& out) {
        const size_t nf = w.size() / 2;
        if (std::fabs(r - 1.0) <= 1e-3) {
            const size_t from = std::min((size_t)std::ceil(rpos), nf);   // frames before rpos were already played
            out.insert(out.end(), w.begin() + from * 2, w.end()); w.clear(); rpos = 0; return;
        }
        const int taps = 2 * half;
        while ((size_t)rpos + half < nf) {
            const size_t i = (size_t)rpos;
            const double ph = (rpos - (double)i) * kPhases;
            const int p0 = (int)ph; const float t = (float)(ph - p0);
            const float* a = &fir[(size_t)p0 * taps];
            const float* b = a + taps;
            float l = 0, rr = 0;
            int k = 0;
#if defined(__SSE2__)
            if (i + 1 >= (size_t)half) {       // whole window inside the buffer: two frames per register
                const float* x = w.data() + (i + 1 - half) * 2;
                const __m128 vt = _mm_set1_ps(t);
                __m128 acc0 = _mm_setzero_ps(), acc1 = _mm_setzero_ps();
                for (; k + 4 <= taps; k += 4) {
                    const __m128 ak = _mm_loadu_ps(a + k);
                    const __m128 c = _mm_add_ps(ak, _mm_mul_ps(_mm_sub_ps(_mm_loadu_ps(b + k), ak), vt));
                    acc0 = _mm_add_ps(acc0, _mm_mul_ps(_mm_loadu_ps(x + 2 * k), _mm_unpacklo_ps(c, c)));
                    acc1 = _mm_add_ps(acc1, _mm_mul_ps(_mm_loadu_ps(x + 2 * k + 4), _mm_unpackhi_ps(c, c)));
                }
                float sum[4]; _mm_storeu_ps(sum, _mm_add_ps(acc0, acc1));
                l = sum[0] + sum[2]; rr = sum[1] + sum[3];
            }
#endif
            for (; k < taps; k++) {
                long long j = (long long)i + k - half + 1; if (j < 0) j = 0;
                const float c = a[k] + (b[k] - a[k]) * t;
                l += w[(size_t)j * 2] * c; rr += w[(size_t)j * 2 + 1] * c;
            }
            out.push_back(l); out.push_back(rr);
            rpos += r;
        }
        // keep `half` frames of history for the next call
        const size_t at_ = (size_t)rpos, drop = at_ > (size_t)half ? std::min(at_ - half, nf) : 0;
        if (drop > 0) { w.erase(w.begin(), w.begin() + drop * 2); rpos -= (double)drop; }
    }

    void process(const float* x, int frames, std::vector<float>& out) {
        in.insert(in.end(), x, x + (size_t)frames * 2);
        if (std::fabs(Ts - 1.0) > 1e-3) wsola();
        else {
            // the speed was changed a moment ago: what lies before `cont` was played already
            const size_t from = first ? 0 : (size_t)clampv((double)(cont - base), 0.0, (double)(in.size() / 2));
            w.insert(w.end(), in.begin() + from * 2, in.end()); in.clear(); base = 0; first = true;
        }
        resample(out);
    }
};

// ----------------------------------------------------------------------------- look-ahead peak limiter
// The gain starts falling 5 ms BEFORE a peak arrives and moves smoothly, so it does not bend the waveform
// of bass notes the way an instant-attack limiter does. Output is delayed by the same 5 ms.
struct Limiter {
    size_t n = 0, pos = 0, head = 0, count = 0; uint64_t t = 0;
    size_t busy = 0; bool level = true;                   // samples until every gain it still needs is 1; `avg` is exactly 1
    std::vector<float> dl, dr;                            // delayed audio
    std::vector<double> avg; double sum = 0, held = 1.0;  // moving average = smooth attack
    std::vector<std::pair<uint64_t, double>> q;           // sliding-window minimum (ring)
    void init(size_t len) { n = std::max<size_t>(len, 1); dl.resize(n); dr.resize(n); avg.resize(n); q.resize(n + 2); clear(); }
    void clear() {
        std::fill(dl.begin(), dl.end(), 0.f); std::fill(dr.begin(), dr.end(), 0.f); std::fill(avg.begin(), avg.end(), 1.0);
        sum = (double)n; held = 1.0; pos = head = count = 0; t = 0; busy = 0; level = true;
    }
    inline void run(double& l, double& r, double ceil, double rel) {
        const double pk = std::max(std::fabs(l), std::fabs(r)), need = pk > ceil ? ceil / pk : 1.0;
        const size_t cap = q.size();
        while (count && q[(head + count - 1) % cap].second >= need) count--;
        q[(head + count) % cap] = {t, need}; count++;
        while (q[head].first + n < t) { head = (head + 1) % cap; count--; }
        const double low = q[head].second;
        held = std::min(low, 1.0 - (1.0 - held) * rel);
        if (held < 1.0 - 1e-9) busy = n; else if (busy) busy--;
        level = false;
        sum += held - avg[pos]; avg[pos] = held;
        const double g = std::min(1.0, sum / (double)n);
        const double ol = dl[pos], orr = dr[pos]; dl[pos] = (float)l; dr[pos] = (float)r;
        if (++pos >= n) pos = 0;
        t++;
        l = ol * g; r = orr * g;
    }
    // The same for a whole block at once, when there is nothing to limit: not `busy`, and no peak in `pcm` is above the
    // ceiling once it is multiplied by `gain`. What is left is the delay.
    void pass(float* pcm, size_t frames, double gain) {
        if (!level) { std::fill(avg.begin(), avg.end(), 1.0); sum = (double)n; held = 1.0; level = true; }
        t += frames;
        head = 0; count = 1; q[0] = {t - 1, 1.0};
        while (frames) {
            const size_t k = std::min(frames, n - pos);
            float *__restrict a = dl.data() + pos, *__restrict b = dr.data() + pos, *__restrict x = pcm;
            for (size_t i = 0; i < k; i++) {
                const float l = (float)(x[2 * i] * gain), r = (float)(x[2 * i + 1] * gain);
                x[2 * i] = a[i]; x[2 * i + 1] = b[i]; a[i] = l; b[i] = r;
            }
            pcm += 2 * k; frames -= k; pos += k; if (pos >= n) pos = 0;
        }
    }
};

// ----------------------------------------------------------------------------- the chain
struct Dsp {
    double sr;
    Params p;
    // derived
    Biquad bq[15 + kEqBands];
    std::vector<int> act;
    Biquad kbp;
    bool kOn = false, lpOn = false, vibOn = false, tremOn = false, rotOn = false, echoOn = false, rvOn = false, cOn = false, mixOn = false, tsOn = false, active = false, limOn = false;
    double vTarget = 1.0, vCur = 1.0, preamp = 1.0;
    double limCeil = 0.89, limRelCoef = 0;
    Limiter lim;
    double lpY[2] = {0, 0};
    double vibPh = 0, tremPh = 0, rotPh = 0;
    std::vector<float> vibBuf[2]; size_t vibIdx = 0;
    std::vector<float> echoBuf[2]; size_t echoIdx = 0, echoLen = 0;
    Reverb rv;
    double cEnv = 0;
    TimeScale ts;
    // gains that glide to their target (10 ms) instead of jumping: a jump is an audible click
    double preCur = 1.0, echoCur = 0, wetCur = 0, dryCur = 1.0;
    double echoTarget = 0, wetTarget = 0, dryTarget = 1.0;
    bool fresh = true;                       // nothing played yet: start at the targets, no glide
    void snap() { preCur = preamp; echoCur = echoTarget; wetCur = wetTarget; dryCur = dryTarget; }

    explicit Dsp(double s) : sr(s) { ts.configure(s); }

    static void split(const std::string& s, std::vector<std::string>& out) {
        size_t a = 0; for (;;) { size_t b = s.find('.', a); out.push_back(s.substr(a, b == std::string::npos ? b : b - a)); if (b == std::string::npos) break; a = b + 1; }
    }

    int set(const std::string& key, double v) {
        std::vector<std::string> t; split(key, t);
        if (t.size() < 2) return -1;
        const std::string &a = t[0], &b = t[1];
        if (a == "gain") { if (b == "preamp") p.preampDb = v; else if (b == "volume") p.volume = v; else return -1; }
        else if (a == "mix") {
            if (b == "ll") p.mix[0] = v; else if (b == "lr") p.mix[1] = v; else if (b == "rl") p.mix[2] = v; else if (b == "rr") p.mix[3] = v;
            else if (b == "mono") p.mono = v != 0; else if (b == "swap") p.swap = v != 0;
            else if (b == "invl") p.invL = v != 0; else if (b == "invr") p.invR = v != 0;
            else if (b == "balance") p.balance = clampv(v, -1.0, 1.0); else if (b == "width") p.width = clampv(v, 0.0, 4.0);
            else return -1;
        }
        else if (a == "eq" && t.size() == 3) {
            int i = band_index(b); if (i < 0 || i >= kEqBands) return -1;
            EqSpec& e = p.eq[i]; const std::string& c = t[2];
            if (c == "on") { e.on = v != 0; return 0; }
            if (c == "type") e.type = clampv((int)v, 0, 7); else if (c == "freq") e.f = v; else if (c == "gain") e.gain = v;
            else if (c == "q") e.q = v; else if (c == "mode") e.mode = clampv((int)v, 0, 4); else return -1;
            e.on = true;
        }
        else if (a == "geq") { int i = band_index(b); if (i < 0 || i >= 15) return -1; p.geq[i] = v; }
        else if (a == "karaoke") {
            if (b == "level") p.kLevel = v; else if (b == "mono") p.kMono = v; else if (b == "band") p.kBand = v; else if (b == "width") p.kWidth = v; else if (b != "on") return -1;
            p.kOn = (b == "on") ? v != 0 : true;
        }
        else if (a == "lowpass") { if (b == "smoothing") p.lpSmooth = v; else return -1; }
        else if (a == "distortion") {
            if (b == "sinoffset") p.dSinO = v; else if (b == "sinscale") p.dSinS = v; else if (b == "cosoffset") p.dCosO = v;
            else if (b == "cosscale") p.dCosS = v; else if (b == "tanoffset") p.dTanO = v; else if (b == "tanscale") p.dTanS = v;
            else if (b == "offset") p.dOff = v; else if (b == "scale") p.dScale = v; else if (b != "on") return -1;
            p.dOn = (b == "on") ? v != 0 : true;
        }
        else if (a == "vibrato") { if (b == "freq") p.vibF = v; else if (b == "depth") p.vibD = v; else return -1; }
        else if (a == "tremolo") { if (b == "freq") p.tremF = v; else if (b == "depth") p.tremD = v; else return -1; }
        else if (a == "rotation") { if (b == "hz") p.rotHz = v; else return -1; }
        else if (a == "echo") { if (b == "time") p.echoMs = v; else if (b == "feedback") p.echoFb = v; else if (b == "mix") p.echoMix = v; else return -1; }
        else if (a == "reverb") {
            if (b == "room") p.rvRoom = v; else if (b == "damp") p.rvDamp = v; else if (b == "wet") p.rvWet = v;
            else if (b == "dry") p.rvDry = v; else if (b == "width") p.rvWidth = v; else return -1;
        }
        else if (a == "comp") {
            if (b == "on") p.cOn = v != 0; else if (b == "threshold") { p.cThr = v; p.cOn = true; } else if (b == "ratio") p.cRatio = v;
            else if (b == "attack") p.cAtk = v; else if (b == "release") p.cRel = v; else if (b == "makeup") p.cMake = v; else if (b == "knee") p.cKnee = v; else return -1;
        }
        else if (a == "limiter") { if (b == "on") p.limOn = v != 0 ? 1 : 0; else if (b == "ceiling") p.limCeil = v; else if (b == "release") p.limRel = v; else return -1; }
        else if (a == "timescale") { if (b == "speed") p.tsSpeed = v; else if (b == "pitch") p.tsPitch = v; else if (b == "rate") p.tsRate = v; else return -1; }
        else return -1;
        return 0;
    }

    void commit() {
        preamp = db2lin(p.preampDb); vTarget = p.volume;
        mixOn = p.mix[0] != 1 || p.mix[1] != 0 || p.mix[2] != 0 || p.mix[3] != 1 || p.mono || p.swap || p.invL || p.invR || p.balance != 0 || p.width != 1.0;
        // EQ: 15 graphic + 32 parametric
        const std::vector<int> prevAct = act;
        act.clear();
        for (int i = 0; i < 15; i++) {
            double db = geqToDb(p.geq[i]);
            if (p.geq[i] != 0) { bq[i].design(BQ_PEAK, sr, kGeqFreq[i], db, kGeqQ); act.push_back(i); }
        }
        for (int i = 0; i < kEqBands; i++) {
            const EqSpec& e = p.eq[i]; if (!e.on) continue;
            bool gainType = e.type == BQ_PEAK || e.type == BQ_LOWSHELF || e.type == BQ_HIGHSHELF;
            if (gainType && e.gain == 0) continue;
            bq[15 + i].design(e.type, sr, e.f, e.gain, e.q); act.push_back(15 + i);
        }
        // a band that comes back must not ring with what it remembers from earlier
        for (int i : act) if (std::find(prevAct.begin(), prevAct.end(), i) == prevAct.end()) bq[i].clear();
        kOn = p.kOn && p.kLevel != 0 && p.kMono != 0;
        if (kOn) kbp.design(BQ_BANDPASS, sr, p.kBand, 0, std::max(p.kBand / std::max(p.kWidth, 1.0), 0.1));
        lpOn = p.lpSmooth > 1.0;
        const bool wasVib = vibOn;
        vibOn = p.vibF > 0 && p.vibD > 0; tremOn = p.tremF > 0 && p.tremD > 0; rotOn = p.rotHz != 0;
        if (vibOn && vibBuf[0].empty()) { size_t n = (size_t)(sr * 0.02) + 8; vibBuf[0].assign(n, 0.f); vibBuf[1].assign(n, 0.f); vibIdx = 0; }
        if (vibOn && !wasVib) for (auto& b : vibBuf) std::fill(b.begin(), b.end(), 0.f);
        echoOn = p.echoMs > 0 && p.echoMix > 0;
        echoTarget = echoOn ? p.echoMix : 0.0;
        // switched on after silence: drop the old echoes
        if (echoOn && echoCur == 0) for (auto& b : echoBuf) std::fill(b.begin(), b.end(), 0.f);
        if (echoOn) {
            size_t n = (size_t)(clampv(p.echoMs, 1.0, 2000.0) * sr / 1000.0);
            if (echoBuf[0].size() != n) { echoBuf[0].assign(n, 0.f); echoBuf[1].assign(n, 0.f); echoIdx = 0; }
            echoLen = n;
        }
        rvOn = p.rvWet > 0;
        if (rvOn && !rv.ready) rv.init(sr);
        else if (rvOn && wetCur == 0) rv.clear();
        wetTarget = rvOn ? p.rvWet : 0.0; dryTarget = rvOn ? p.rvDry : 1.0;
        cOn = p.cOn && p.cRatio > 1.0;
        double sp = clampv(p.tsSpeed, 0.1, 8.0), pi = clampv(p.tsPitch, 0.1, 8.0), ra = clampv(p.tsRate, 0.1, 8.0);
        ts.Ts = clampv(sp / pi, 0.25, 4.0); ts.r = clampv(pi * ra, 0.25, 4.0);
        bool wasTs = tsOn; tsOn = ts.active(); if (wasTs && !tsOn) ts.reset();
        bool anyEffect = preamp != 1.0 || vTarget != 1.0 || mixOn || !act.empty() || kOn || lpOn || p.dOn || vibOn || tremOn || rotOn || echoOn || rvOn || cOn;
        active = anyEffect || tsOn;
        ts.design();
        if (fresh || !active) snap();
        bool wasLim = limOn;
        limOn = p.limOn == -1 ? anyEffect : p.limOn == 1;
        if (limOn && lim.n == 0) lim.init((size_t)(sr * 0.005));
        else if (limOn && !wasLim) lim.clear();
        limCeil = db2lin(std::min(p.limCeil, 0.0));
        limRelCoef = std::exp(-1.0 / (std::max(p.limRel, 1.0) * 0.001 * sr));
    }

    void reset_state() {
        for (auto& b : bq) b.clear();
        kbp.clear(); lpY[0] = lpY[1] = 0; vibPh = tremPh = rotPh = 0;
        for (int c = 0; c < 2; c++) { std::fill(vibBuf[c].begin(), vibBuf[c].end(), 0.f); std::fill(echoBuf[c].begin(), echoBuf[c].end(), 0.f); }
        rv.clear(); cEnv = 0; lim.clear(); ts.reset(); vCur = vTarget; snap(); fresh = true;
    }

    double tempo() const { return tsOn ? ts.Ts * ts.r : 1.0; }

    // cascade of biquads. Plain stereo bands run L and R together in one SIMD register.
    void equalize(float* pcm, uint32_t frames) {
#if defined(__SSE2__)
        bool stereo = true;
        for (int idx : act) if (idx >= 15 && p.eq[idx - 15].mode != 0) stereo = false;
        if (stereo) {
            struct Lane { __m128d b0, b1, b2, a1, a2, z1, z2; } v[15 + kEqBands];
            const size_t n = act.size();
            for (size_t k = 0; k < n; k++) {
                const Biquad& f = bq[act[k]];
                v[k] = { _mm_set1_pd(f.b0), _mm_set1_pd(f.b1), _mm_set1_pd(f.b2), _mm_set1_pd(f.a1), _mm_set1_pd(f.a2),
                         _mm_loadu_pd(f.z1), _mm_loadu_pd(f.z2) };
            }
            for (uint32_t i = 0; i < frames; i++) {
                __m128d x = _mm_set_pd(pcm[2 * i + 1], pcm[2 * i]);
                for (size_t k = 0; k < n; k++) {
                    Lane& f = v[k];
                    const __m128d y = _mm_add_pd(_mm_mul_pd(f.b0, x), f.z1);
                    f.z1 = _mm_add_pd(_mm_sub_pd(_mm_mul_pd(f.b1, x), _mm_mul_pd(f.a1, y)), f.z2);
                    f.z2 = _mm_sub_pd(_mm_mul_pd(f.b2, x), _mm_mul_pd(f.a2, y));
                    x = y;
                }
                _mm_storel_pi(reinterpret_cast<__m64*>(pcm + 2 * i), _mm_cvtpd_ps(x));
            }
            for (size_t k = 0; k < n; k++) { _mm_storeu_pd(bq[act[k]].z1, v[k].z1); _mm_storeu_pd(bq[act[k]].z2, v[k].z2); }
            return;
        }
#endif
        for (uint32_t i = 0; i < frames; i++) {
            double l = pcm[2 * i], r = pcm[2 * i + 1];
            for (int idx : act) {
                Biquad& f = bq[idx];
                switch (idx < 15 ? 0 : p.eq[idx - 15].mode) {
                case 0: l = f.run(0, l); r = f.run(1, r); break;
                case 1: l = f.run(0, l); break;
                case 2: r = f.run(1, r); break;
                case 3: { double m = 0.5 * (l + r), s = 0.5 * (l - r); m = f.run(0, m); l = m + s; r = m - s; break; }
                default: { double m = 0.5 * (l + r), s = 0.5 * (l - r); s = f.run(1, s); l = m + s; r = m - s; break; }
                }
            }
            pcm[2 * i] = (float)l; pcm[2 * i + 1] = (float)r;
        }
    }

    // Volume and limiter of a whole block at once, which is all there is to do in most rooms. false: something moves or is
    // too loud, it has to be done sample by sample.
    bool volume_only(float* pcm, uint32_t frames) {
        if (vCur != vTarget) return false;
        const size_t len = (size_t)frames * 2;
        if (!limOn) { const double v = vCur; for (size_t i = 0; i < len; i++) pcm[i] = (float)clampv(pcm[i] * v, -1.0, 1.0); return true; }
        if (lim.busy) return false;
        float peak = 0; for (size_t i = 0; i < len; i++) peak = std::max(peak, std::fabs(pcm[i]));
        if (!(peak * std::fabs(vCur) <= limCeil)) return false;
        lim.pass(pcm, frames, vCur);
        return true;
    }

    void process(float* pcm, uint32_t frames) {
        DenormalGuard denormals;
        if (!active) return;
        fresh = false;
        const bool eqOn = !act.empty();
        const double dt = 1.0 / sr;
        const double vibMax = 0.008 * sr;
        const double balL = std::min(1.0, 1.0 - p.balance), balR = std::min(1.0, 1.0 + p.balance);
        const double cAtk = std::exp(-1.0 / (std::max(p.cAtk, 0.1) * 0.001 * sr)), cRel = std::exp(-1.0 / (std::max(p.cRel, 1.0) * 0.001 * sr));
        const double cSlope = cOn ? (1.0 / p.cRatio - 1.0) : 0.0, cMake = db2lin(p.cMake);
        const float rvFb = (float)(p.rvRoom * 0.28 + 0.7), rvD1 = (float)(p.rvDamp * 0.4), rvD2 = 1.0f - rvD1;
        const double rvK1 = 3.0 * (p.rvWidth / 2 + 0.5), rvK2 = 3.0 * ((1 - p.rvWidth) / 2);
        const double vk = 1.0 - std::exp(-1.0 / (0.01 * sr));   // 10 ms volume smoothing

        // below this peak the compressor cannot reduce anything: skip its log/pow
        const double cFloor = cOn ? db2lin(p.cThr - p.cKnee / 2) : 0.0;
        // slow LFOs (rotation, tremolo) are computed every kCtl samples and ramped in between
        constexpr uint32_t kCtl = 32;
        double rotL = 1, rotR = 1, rotDL = 0, rotDR = 0, trG = 1, trD = 0;
        auto rotGains = [&](double ph, double& gl, double& gr) { double a = (std::sin(ph) + 1.0) * kPi / 4.0; gl = std::cos(a) * 1.41421356; gr = std::sin(a) * 1.41421356; };
        auto tremGain = [&](double ph) { return 1.0 - clampv(p.tremD, 0.0, 1.0) * (0.5 + 0.5 * std::sin(ph)); };

        auto glide = [vk](double& cur, double target) { cur += (target - cur) * vk; if (std::fabs(target - cur) < 1e-6) cur = target; };
        // an effect that was just switched off keeps running until its gain has faded out
        const bool echoRun = echoLen > 0 && (echoTarget > 0 || echoCur > 0);
        const bool rvRun = rv.ready && (wetTarget > 0 || wetCur > 0 || dryCur != dryTarget);

        // stage 1: preamp + channel mix
        if (mixOn || preCur != 1.0 || preamp != 1.0) for (uint32_t i = 0; i < frames; i++) {
            double l = pcm[2 * i], r = pcm[2 * i + 1];
            glide(preCur, preamp);
            l *= preCur; r *= preCur;
            if (mixOn) {
                double nl = l * p.mix[0] + r * p.mix[2], nr = l * p.mix[1] + r * p.mix[3]; l = nl; r = nr;
                if (p.mono) { l = r = 0.5 * (l + r); }
                if (p.swap) std::swap(l, r);
                if (p.invL) l = -l;
                if (p.invR) r = -r;
                l *= balL; r *= balR;
                if (p.width != 1.0) { double m = 0.5 * (l + r), s = 0.5 * (l - r) * p.width; l = m + s; r = m - s; }
            }
            pcm[2 * i] = (float)l; pcm[2 * i + 1] = (float)r;
        }
        // stage 2: EQ
        if (eqOn) equalize(pcm, frames);
        // stage 3: everything else
        if (!(kOn || lpOn || p.dOn || vibOn || tremOn || rotOn || echoRun || rvRun || cOn) && volume_only(pcm, frames)) return;
        for (uint32_t i = 0; i < frames; i++) {
            double l = pcm[2 * i], r = pcm[2 * i + 1];
            if (kOn) { double v = kbp.run(0, 0.5 * (l + r)) * p.kLevel * p.kMono; l -= v; r -= v; }
            if (lpOn) { lpY[0] += (l - lpY[0]) / p.lpSmooth; lpY[1] += (r - lpY[1]) / p.lpSmooth; l = lpY[0]; r = lpY[1]; }
            if (p.dOn) {
                auto d = [&](double x) {
                    // as lavadsp does it, which Lavalink uses
                    const double s = p.dSinO + std::sin(x * p.dSinS), c = p.dCosO + std::cos(x * p.dCosS), t = p.dTanO + std::tan(x * p.dTanS);
                    return clampv(p.dOff + p.dScale * s * c * t, -1.0, 1.0);
                };
                l = d(l); r = d(r);
            }
            if (vibOn) {
                double lfo = 0.5 + 0.5 * std::sin(vibPh); vibPh += 2 * kPi * p.vibF * dt; if (vibPh > 2 * kPi) vibPh -= 2 * kPi;
                double dly = 1.0 + clampv(p.vibD, 0.0, 1.0) * vibMax * lfo;
                size_t n = vibBuf[0].size();
                vibBuf[0][vibIdx] = (float)l; vibBuf[1][vibIdx] = (float)r;
                double rp = (double)vibIdx - dly; while (rp < 0) rp += (double)n;
                size_t i0 = (size_t)rp % n, i1 = (i0 + 1) % n; double fr = rp - std::floor(rp);
                l = vibBuf[0][i0] * (1 - fr) + vibBuf[0][i1] * fr; r = vibBuf[1][i0] * (1 - fr) + vibBuf[1][i1] * fr;
                vibIdx = (vibIdx + 1) % n;
            }
            if (tremOn) {
                if (i % kCtl == 0) {
                    const uint32_t n = std::min(kCtl, frames - i);
                    const double next = tremPh + 2 * kPi * p.tremF * dt * n;
                    trG = tremGain(tremPh); trD = (tremGain(next) - trG) / n;
                    tremPh = std::fmod(next, 2 * kPi);
                }
                l *= trG; r *= trG; trG += trD;
            }
            if (rotOn) {
                if (i % kCtl == 0) {
                    const uint32_t n = std::min(kCtl, frames - i);
                    const double next = rotPh + 2 * kPi * p.rotHz * dt * n;
                    double el, er;
                    rotGains(rotPh, rotL, rotR); rotGains(next, el, er);
                    rotDL = (el - rotL) / n; rotDR = (er - rotR) / n;
                    rotPh = std::fmod(next, 2 * kPi);
                }
                l *= rotL; r *= rotR; rotL += rotDL; rotR += rotDR;
            }
            if (echoRun) {
                glide(echoCur, echoTarget);
                double dl = echoBuf[0][echoIdx], dr = echoBuf[1][echoIdx];
                echoBuf[0][echoIdx] = (float)(l + dl * p.echoFb); echoBuf[1][echoIdx] = (float)(r + dr * p.echoFb);
                if (++echoIdx >= echoLen) echoIdx = 0;
                l += dl * echoCur; r += dr * echoCur;
            }
            if (rvRun) {
                glide(wetCur, wetTarget); glide(dryCur, dryTarget);
                float in = (float)((l + r) * 0.015), ol = 0, orr = 0;
                for (int k = 0; k < 8; k++) { ol += rv.cl[k].process(in, rvFb, rvD1, rvD2); orr += rv.cr[k].process(in, rvFb, rvD1, rvD2); }
                for (int k = 0; k < 4; k++) { ol = rv.al[k].process(ol); orr = rv.ar[k].process(orr); }
                double nl = dryCur * l + wetCur * (ol * rvK1 + orr * rvK2), nr = dryCur * r + wetCur * (orr * rvK1 + ol * rvK2); l = nl; r = nr;
            }
            if (cOn) {
                const double pkIn = std::max(std::fabs(l), std::fabs(r));
                double gr = 0;
                if (pkIn > cFloor) {
                    const double over = lin2db(pkIn) - p.cThr;
                    if (2 * std::fabs(over) <= p.cKnee) gr = cSlope * (over + p.cKnee / 2) * (over + p.cKnee / 2) / (2 * std::max(p.cKnee, 1e-6));
                    else if (over > 0) gr = cSlope * over;
                }
                double co = gr < cEnv ? cAtk : cRel; cEnv = gr + co * (cEnv - gr);
                double g = cEnv > -1e-4 ? cMake : db2lin(cEnv) * cMake; l *= g; r *= g;
            }
            vCur += (vTarget - vCur) * vk; if (std::fabs(vTarget - vCur) < 1e-6) vCur = vTarget;
            l *= vCur; r *= vCur;
            if (limOn) lim.run(l, r, limCeil, limRelCoef);
            pcm[2 * i] = (float)clampv(l, -1.0, 1.0); pcm[2 * i + 1] = (float)clampv(r, -1.0, 1.0);
        }
    }
};
} // namespace

extern "C" {
void*    aw_dsp_new(uint32_t sr) { return new Dsp((double)sr); }
void     aw_dsp_free(void* d) { delete static_cast<Dsp*>(d); }
void     aw_dsp_reset_params(void* d) { static_cast<Dsp*>(d)->p = Params(); }
int      aw_dsp_set(void* d, const char* key, double v) { return static_cast<Dsp*>(d)->set(key, v); }
void     aw_dsp_commit(void* d) { static_cast<Dsp*>(d)->commit(); }
int      aw_dsp_is_identity(void* d) { return static_cast<Dsp*>(d)->active ? 0 : 1; }
int      aw_dsp_timescale_active(void* d) { return static_cast<Dsp*>(d)->tsOn ? 1 : 0; }
double   aw_dsp_tempo(void* d) { return static_cast<Dsp*>(d)->tempo(); }
void     aw_dsp_reset_state(void* d) { static_cast<Dsp*>(d)->reset_state(); }
void     aw_dsp_process(void* d, float* pcm, uint32_t frames) { static_cast<Dsp*>(d)->process(pcm, frames); }
// Variable-length pre-stage. Writes at most `cap` frames to out; returns frames written.
uint32_t aw_dsp_timescale(void* d, const float* in, uint32_t frames, float* out, uint32_t cap) {
    DenormalGuard denormals;
    Dsp* s = static_cast<Dsp*>(d);
    std::vector<float> tmp;
    s->ts.process(in, (int)frames, tmp);
    size_t n = std::min<size_t>(tmp.size() / 2, cap);
    std::memcpy(out, tmp.data(), n * 2 * sizeof(float));
    return (uint32_t)n;
}
} // extern "C"
