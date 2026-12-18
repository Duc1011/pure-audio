# PureAudio

Ứng dụng tối ưu hóa âm thanh toàn hệ thống **1 chạm** viết hoàn toàn bằng **Rust** (`~5.9 MB`), thiết kế riêng cho **tai nghe dây (3.5mm / DAC)** trên Windows bằng đường truyền **WASAPI Exclusive 24-bit** và lõi xử lý tín hiệu số **64-bit float (`f64`)**.

---

## Tính năng chính

- **1-Click System-Wide Optimizer:** Bật/tắt toàn bộ chuỗi xử lý chỉ với 1 nút nguồn, tự động chuyển thiết bị phát mặc định sang VB-Cable khi bật và tự động khôi phục lại như cũ khi tắt hoặc đóng app.
- **Bỏ qua Windows Audio Stack (WASAPI Exclusive 24-bit):** Đẩy trực tiếp tín hiệu PCM 24-bit ra phần cứng DAC (ví dụ Realtek ALC257), tránh hoàn toàn Windows Mixer, bộ nén gây méo tiếng `CAudioLimiter` và các APO trung gian (như Nahimic).
- **Lõi DSP 64-bit Float (`f64`):**
  - **Linear-Phase FIR EQ (4096 taps):** Chập FFT Overlap-Add bằng `rustfft` không gây lệch pha; tích hợp 4 preset (`Pure Flat`, `Audiophile`, `Warm`, `Vocal`) và hỗ trợ nạp trực tiếp file **AutoEq ParametricEQ (`.txt`)**.
  - **High-Precision Sinc Resampler:** Chuyển đổi tần số lấy mẫu bằng `rubato` (`f64`) khi đầu vào và đầu ra khác sample rate (pass-through khi trùng tần số).
  - **BS2B Crossfeed (`700 Hz / 4.5 dB`):** Làm tự nhiên âm trường tai nghe dây, giảm mỏi tai khi nghe lâu.
  - **Gain Boost (`0.0 dB` → `+12.0 dB`):** Khuếch đại mượt mà cho các nguồn nhạc nhỏ.
  - **4x Oversampled True-Peak Limiter (`-0.3 dBTP`):** Ngăn inter-sample clipping trước khi đi vào DAC.
  - **TPDF 24-bit Dithering:** Lượng tử hóa sạch từ `f64` sang 24-bit/32-bit/16-bit PCM.
- **An toàn phần cứng & ổn định dài lâu:**
  - Tự động khóa âm lượng phần cứng (`Headphones`, `CABLE Input`, `CABLE Output`) ở mức **100%** trước khi mở Exclusive stream và khôi phục mức cũ khi tắt.
  - Cơ chế cắt đệm chống trôi đồng hồ (**clock-drift high-water mark**) giữ độ trễ ổn định khi nghe liên tục nhiều giờ.
- **Giao diện Studio tối giản (`eframe` / `egui`):** Hiển thị đường đáp tuyến EQ 20 Hz – 20 kHz theo thời gian thực, thanh đo VU stereo 32 bóng LED, và điều chỉnh mọi thông số DSP không gây khựng/reset tiếng.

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
   ├── Preamp (0.0 dB ở Pure Flat, hoặc theo Preset / AutoEq)
   ├── Linear-Phase FIR EQ (4096 taps, Zero-Phase)
   ├── Rubato Sinc Resampler (nếu khác sample rate)
   ├── BS2B Crossfeed (tùy chọn)
   ├── Master Volume & Gain Boost (ramp mượt chống nhảy bước)
   ├── 4x Oversampled True-Peak Limiter (-0.3 dBTP)
   └── 24-bit TPDF Dither
   │
   ▼
WASAPI Exclusive Mode (24-bit / 48000 Hz) ──▶ Tai nghe dây (Realtek DAC)
```

---

## Cấu trúc thư mục

```text
pure-audio/
├── assets/
│   └── PureAudio.ico         # Icon ứng dụng (256x256)
├── src/
│   ├── main.rs               # Điểm vào app, gắn icon cửa sổ, CLI --probe
│   ├── ui.rs                 # Giao diện Studio Dashboard (eframe/egui)
│   ├── audio/
│   │   ├── mod.rs
│   │   ├── devices.rs        # Quét thiết bị, IPolicyConfig, IAudioEndpointVolume
│   │   └── wasapi_engine.rs  # Luồng Capture/Render WASAPI Exclusive + chống trôi clock
│   └── dsp/
│       ├── mod.rs            # DspPipeline f64, Gain Boost, TPDF Dither, Telemetry
│       ├── fir_eq.rs         # Linear-Phase FIR 4096-tap & AutoEq .txt parser
│       ├── crossfeed.rs      # BS2B stereo crossfeed
│       ├── limiter.rs        # 4x oversampled True-Peak Limiter
│       └── resampler.rs      # Rubato SincFixedIn f64 resampler
├── Cargo.toml
├── .gitignore
└── README.md
```

---

## Yêu cầu hệ thống

1. **Windows 10 / Windows 11 (64-bit)**.
2. **VB-Audio Virtual Cable** (cài 1 lần duy nhất): tải miễn phí tại https://vb-audio.com/Cable/, giải nén và chạy `VBCABLE_Setup_x64.exe` bằng quyền **Administrator**.
3. *(Nếu tự build từ mã nguồn)* **Rust toolchain** (MSVC) + **Visual Studio Build Tools (C++ workload)**.

---

## Build, Kiểm thử & Kiểm tra phần cứng

Mở PowerShell / Developer Command Prompt (hoặc môi trường có `vcvars64.bat`):

```powershell
# Chạy toàn bộ unit test lõi DSP
cargo test

# Build bản Release tối ưu (~5.9 MB)
cargo build --release

# Kiểm tra thiết bị âm thanh, VB-Cable và khả năng WASAPI Exclusive (không phát tiếng)
.\target\release\pure-audio.exe --probe
```

---

## Hướng dẫn sử dụng nhanh

1. Cắm tai nghe dây vào cổng 3.5mm và đảm bảo đã cài **VB-Audio Virtual Cable**.
2. Mở `pure-audio.exe`.
3. Bấm **nút nguồn tròn ở giữa** để kích hoạt đường truyền **Pure 64-bit Exclusive**.
4. Chọn preset chất âm phù hợp hoặc bấm **`Nạp AutoEq (.txt)`** để nhập cấu hình cân chỉnh chuẩn cho mẫu tai nghe của bạn.
5. Khi muốn quay về mặc định Windows, chỉ cần bấm tắt nút nguồn hoặc đóng ứng dụng.
