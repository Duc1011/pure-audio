# PureAudio

Ứng dụng tối ưu hóa âm thanh toàn hệ thống **1 chạm** viết hoàn toàn bằng **Rust** (`~6 MB`), hoạt động trên **mọi máy Windows 10/11 (64-bit)** — cả chip âm thanh tích hợp (Realtek, Conexant...) lẫn **USB DAC rời** — bằng đường truyền **WASAPI Exclusive 24-bit** và lõi xử lý tín hiệu số **64-bit float (`f64`)**.

---

## Tải về (GitHub Releases)

- **Bản phát hành mới nhất:** [Tải PureAudio tại GitHub Releases](https://github.com/Duc1011/pure-audio/releases/latest)
- Không cần cài Rust hay .NET — chỉ cần tải file `.exe` (hoặc `.zip`) và chạy trực tiếp.

---

## Tính năng chính

- **1-Click System-Wide Optimizer:** Bật/tắt toàn bộ chuỗi xử lý chỉ với 1 nút nguồn, tự động chuyển thiết bị phát mặc định sang VB-Cable khi bật và tự động khôi phục lại như cũ khi tắt hoặc đóng app.
- **Tương thích mọi máy Windows & tự Bypass OEM APO:** Đẩy trực tiếp tín hiệu PCM 24-bit qua **WASAPI Exclusive Mode**, bỏ qua hoàn toàn Windows Mixer, bộ nén gây méo `CAudioLimiter`, và các lớp xử lý âm thanh của hãng (tự nhận diện **Nahimic, Dolby Audio, DTS Audio, Waves MaxxAudio, Sonic Studio, Bang & Olufsen**).
- **Lõi DSP 64-bit Float (`f64`) — Zero-Allocation Real-Time:**
  - **Mastering 3-Band Tone (`Linear-Phase FIR 4096 taps`):**
    - `BASS` (**85 Hz**, Low-Shelf, `Q = 0.71`): sâu và gọn, né vùng gây ù `200–350 Hz`.
    - `VOCAL` (**2.2 kHz**, Peaking, `Q = 0.90`): rõ giọng hát, không chói gắt.
    - `TREBLE` (**9.5 kHz**, High-Shelf, `Q = 0.71`): thoáng và tơi, né vùng rít `4–6 kHz`.
  - **Zero-Click FIR Crossfade (20 ms):** Trộn mượt giữa 2 bộ lọc FIR khi kéo thanh trượt lúc đang phát nhạc.
  - **Dynamic Loudness (ISO 226):** Tự động bù nhẹ Sub-bass & Treble khi nghe ở âm lượng nhỏ (`< 85%`).
  - **A/B Comparison với Auto-Gain:** Chuyển nhanh giữa âm gốc và âm đã tinh chỉnh kèm tự bù độ lớn để so sánh công bằng.
  - **AutoEq (`.txt`) Import:** Hỗ trợ nạp file ParametricEQ `.txt` chuẩn AutoEq và chồng trực tiếp lên 3 thanh Mastering.
  - **BS2B Crossfeed (`700 Hz / 4.5 dB`):** Làm tự nhiên âm trường tai nghe dây, giảm mỏi tai khi nghe lâu.
  - **Rubato Sinc Resampler (`f64`):** Chuyển đổi sample rate chính xác cao khi khác tần số (pass-through khi trùng).
  - **Gain Boost (`0.0 dB` → `+12.0 dB`) + 4x Oversampled True-Peak Limiter (`-0.3 dBTP`):** Tăng âm lượng nguồn nhạc nhỏ mà không vỡ tiếng.
  - **TPDF 24-bit Dithering:** Lượng tử hóa sạch từ `f64` sang 24-bit/32-bit/16-bit PCM.
- **Ổn định & an toàn phần cứng:**
  - Tự động đẩy âm lượng phần cứng (`Headphones`/DAC, `CABLE Input`, `CABLE Output`) lên **100%** trước khi mở Exclusive stream và khôi phục mức cũ khi tắt.
  - Cơ chế cắt đệm chống trôi đồng hồ (**clock-drift high-water mark**) giữ độ trễ ổn định khi nghe nhiều giờ.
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
   ├── Linear-Phase FIR EQ (4096 taps, Zero-Click 20 ms Crossfade)
   ├── Rubato Sinc Resampler (nếu khác sample rate)
   ├── BS2B Crossfeed (tùy chọn)
   ├── Master Volume & Gain Boost + A/B Auto-Gain (ramp mượt)
   ├── 4x Oversampled True-Peak Limiter (-0.3 dBTP)
   └── 24-bit TPDF Dither + 64-band FFT Spectrum Telemetry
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
│       ├── limiter.rs             # 4x oversampled True-Peak Limiter
│       └── resampler.rs           # Rubato SincFixedIn f64 resampler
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
