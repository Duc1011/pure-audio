# PureAudio

Ứng dụng tối ưu hóa âm thanh toàn hệ thống **1 chạm** viết hoàn toàn bằng **Rust** (`~6 MB`), hoạt động trên **Windows 10/11 (64-bit)** khi thiết bị/driver hỗ trợ **WASAPI Exclusive** và đã cài **VB-CABLE** — cả chip âm thanh tích hợp (Realtek, Conexant...) lẫn **USB DAC rời** — bằng đường truyền **WASAPI Exclusive** (ưu tiên **PCM 24-bit**, có thể đàm phán **PCM32** hoặc **PCM16** tùy thiết bị) và lõi xử lý tín hiệu số **64-bit float (`f64`)**.

---

## Tải về (GitHub Releases)

- **Bản phát hành mới nhất:** [Tải PureAudio tại GitHub Releases](https://github.com/Duc1011/pure-audio/releases/latest)
- Không cần cài Rust hay .NET — chỉ cần tải file `.exe` (hoặc `.zip`) và chạy trực tiếp.

---

## Tính năng chính

- **1-Click System-Wide Optimizer:** Bật/tắt toàn bộ chuỗi xử lý chỉ với 1 nút nguồn, tự động chuyển thiết bị phát mặc định sang VB-Cable khi bật và tự động khôi phục lại như cũ khi tắt hoặc đóng app.
- **Tương thích Windows 10/11 (64-bit) & Exclusive Render:** Hỗ trợ các thiết bị âm thanh có driver tương thích **WASAPI Exclusive** khi dùng cùng **VB-CABLE**; ưu tiên đẩy trực tiếp tín hiệu PCM 24-bit trên thiết bị hỗ trợ Exclusive (có thể đàm phán PCM32 hoặc PCM16) qua **WASAPI Exclusive Mode** phía đầu ra để bỏ qua Windows Shared Mixer phía render và phát hiện OEM APO trong registry (**Nahimic, Dolby Audio, DTS Audio, Waves MaxxAudio, Sonic Studio, Bang & Olufsen**). *(Lưu ý kỹ thuật: chế độ toàn hệ thống qua VB-CABLE vẫn đi qua Windows Shared Mixer phía đầu vào, vì vậy không phải là bit-perfect toàn tuyến cho mọi nguồn nhạc).*
- **Lõi DSP 64-bit Float (`f64`) — Zero-Allocation Real-Time:**
  - **Mastering 3-Band Tone (`Linear-Phase FIR 4096 taps`, hằng số độ trễ):**
    - `BASS` (**85 Hz**, Low-Shelf, `Q = 0.71`): sâu và gọn, né vùng gây ù `200–350 Hz`.
    - `VOCAL` (**2.2 kHz**, Peaking, `Q = 0.90`): rõ giọng hát, không chói gắt.
    - `TREBLE` (**9.5 kHz**, High-Shelf, `Q = 0.71`): thoáng và tơi, né vùng rít `4–6 kHz`.
  - **Zero-Gap FIR Crossfade (20 ms):** Đồng bộ độ trễ 4096 mẫu cho cả nhánh EQ phẳng lẫn EQ đang bật, kèm bước pre-warm trước khi trộn mượt — không hụt âm khi đi qua ngưỡng `85%` Loudness. *(Lưu ý độ trễ: chế độ live cố định độ trễ DSP khoảng **87,6 ms** ở 48 kHz — `4205` mẫu, kể cả khi tắt FIR/Limiter — để bật/tắt trực tiếp không lặp/rớt mẫu; cần lưu ý nếu dùng cho game hoặc video nhạy trễ).*
  - **Dynamic Loudness (bù âm theo volume):** Tự động bù nhẹ Sub-bass & Treble khi nghe ở âm lượng nhỏ (`< 85%`).
  - **A/B Comparison đồng bộ trễ (Auto-Gain):** Chuyển nhanh giữa nhánh đã xử lý và nhánh khô (bypass toàn bộ FIR EQ, AutoEq, Loudness và Crossfeed) với độ trễ khớp tuyệt đối và tự bù độ lớn.
  - **AutoEq (`.txt`) Import:** Hỗ trợ nạp file ParametricEQ `.txt` chuẩn AutoEq và chồng trực tiếp lên 3 thanh Mastering.
  - **BS2B Crossfeed (`700 Hz / 4.5 dB`, bù phẳng unity):** `H_hi + H_lo = 1.0`, đáp tuyến mono phẳng `0 dB` và `0°` lệch pha toàn dải `20 Hz – 20 kHz`.
  - **Rubato FFT Resampler (`FftFixedIn<f64>`):** Tự động tăng độ dài bộ lọc theo tỷ lệ giảm mẫu (ngăn aliasing ngoài dải cho `96/192 -> 48 kHz`), pass-through khi trùng sample rate.
  - **Gain Boost (`0.0 dB` → `+12.0 dB`) + BS.1770-4 True-Peak Limiter (`-0.3 dBTP`):** Detector polyphase sinc 8×24 tap + lookahead hold/moving-average envelope chống inter-sample peak không cần hard-clip từng mẫu.
  - **TPDF 24-bit Dithering & chuẩn hóa signed PCM chính xác (`2^(N-1)`):** Áp dụng dither đúng 1 lần duy nhất tại bước lượng tử hóa cuối.
- **Ổn định & an toàn phần cứng:**
  - Lưu riêng `eConsole`/`eMultimedia`, không tự bỏ mute nếu người dùng đang mute, xác minh lại volume sau khi đặt và lưu trạng thái phục hồi tại `%APPDATA%\PureAudio\recovery_state.json` phòng trường hợp thoát đột ngột.
  - Hỗ trợ capture `f32`, `i32`, `i24` packed, `i16` và downmix đa kênh sang stereo; theo dõi rõ underrun, dropped capture frames, silence chèn và drift trim.
  - Lưu cấu hình tại `%APPDATA%\PureAudio\config.json` (hoạt động ổn định dù đặt `.exe` ở bất kỳ thư mục nào).
- **Giao diện Studio (`eframe` / `egui`):** Phổ nhạc **FFT 64 băng tần** thời gian thực chạy phía sau đường đáp tuyến EQ 20 Hz – 20 kHz, thanh đo VU stereo 32 bóng LED thẳng hàng.

---

## Kiến trúc đường truyền tín hiệu

```text
Mọi App trên Windows (Chrome, Spotify, YouTube, Game...)
   │
   ▼
VB-Audio Virtual Cable (CABLE Input -> CABLE Output)
   │
   ▼
[PureAudio Engine — Xử lý 64-bit Float (f64) trên luồng Pro Audio]
   ├── Preamp (0.0 dB mặc định, hoặc theo AutoEq)
   ├── Linear-Phase FIR EQ (4096 taps, hằng số độ trễ, Zero-Gap Crossfade 20 ms)
   ├── Rubato FFT Resampler (FftFixedIn<f64>, tỷ lệ động theo downsampling)
   ├── BS2B Crossfeed (unity-sum phẳng mono, tùy chọn)
   ├── Master Volume & Gain Boost + A/B Auto-Gain (ramp mượt)
   ├── BS.1770-4 True-Peak Limiter (8x24 sinc + lookahead hold envelope, -0.3 dBTP)
   └── 24-bit TPDF Dither (2^(N-1) scale) + 64-band FFT Spectrum Telemetry
   │
   ▼
WASAPI Exclusive Mode (24-bit / 48 kHz–96 kHz) ──▶ Tai nghe dây / USB DAC
```

---

## Hướng dẫn sử dụng (3 bước)

1. Tải **PureAudio** từ [GitHub Releases](https://github.com/Duc1011/pure-audio/releases/latest).
2. Cài đặt **VB-Audio Virtual Cable** (chỉ 1 lần duy nhất): tải miễn phí tại https://vb-audio.com/Cable/, giải nén và chạy `VBCABLE_Setup_x64.exe` bằng quyền **Administrator**.
3. Mở **`PureAudio.exe`**, bấm **nút nguồn tròn ở giữa** để kích hoạt **Pure 64-bit Exclusive**. Khi muốn quay về mặc định Windows, chỉ cần bấm tắt hoặc đóng app.

---

## Cấu trúc thư mục

```text
pure-audio/
├── .github/workflows/release.yml  # Tự động test, build & tạo GitHub Release
├── assets/PureAudio.ico           # Icon ứng dụng (nhúng trực tiếp vào .exe)
├── build.rs                       # Nhúng icon vào resource của Windows .exe
├── src/
│   ├── main.rs                    # Điểm vào app, gắn icon cửa sổ, CLI --probe
│   ├── ui.rs                      # Giao diện Studio Dashboard (eframe/egui)
│   ├── audio/
│   │   ├── devices.rs             # Quét thiết bị, nhận diện OEM APO, IPolicyConfig
│   │   └── wasapi_engine.rs       # Capture/Render WASAPI Exclusive + chống trôi clock
│   └── dsp/
│       ├── mod.rs                 # DspPipeline f64, FIR crossfade, A/B, Dither
│       ├── fir_eq.rs              # Linear-Phase FIR, 3-Band Tone, ISO 226, AutoEq
│       ├── spectrum.rs            # Phân tích phổ nhạc FFT 64 băng tần
│       ├── crossfeed.rs           # BS2B stereo crossfeed
│       ├── limiter.rs             # 8x oversampled (24 taps/phase) True-Peak Limiter
│       └── resampler.rs           # Rubato FftFixedIn f64 resampler
├── Cargo.toml
├── LICENSE
└── README.md
```

---

## Build & Kiểm thử từ mã nguồn

Yêu cầu: Windows 10/11 (64-bit), Rust toolchain (MSVC) và Visual Studio Build Tools (C++ workload).

```powershell
# Chạy toàn bộ unit test
cargo test

# Build bản Release tối ưu (nhúng sẵn icon)
cargo build --release

# Kiểm tra thiết bị âm thanh, APO, VB-Cable và khả năng WASAPI Exclusive
.\target\release\pure-audio.exe --probe
```

---

## Giấy phép

Phát hành theo giấy phép **MIT** — xem chi tiết tại file [LICENSE](LICENSE).
