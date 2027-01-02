<div align="center">

<img src="assets/logo.png" width="76" alt="PureAudio logo" />

# PureAudio

**Tối ưu âm thanh 64-bit DSP & phát nhạc trực tiếp WASAPI Exclusive cho Windows 10/11 — viết thuần bằng Rust (~8.5 MB).**

[![Release](https://img.shields.io/github/v/release/Duc1011/pure-audio?color=10b981&label=Release)](https://github.com/Duc1011/pure-audio/releases/latest)
[![Platform](https://img.shields.io/badge/Platform-Windows%2010%2F11%20x64-0ea5e9)](#cài-đặt-nhanh)
[![Built with Rust](https://img.shields.io/badge/Built%20with-Rust-f97316)](#build-từ-mã-nguồn)
[![License: MIT](https://img.shields.io/badge/License-MIT-64748b)](LICENSE)

[Tải bản mới nhất](https://github.com/Duc1011/pure-audio/releases/latest) · [3 Chế độ](#3-chế-độ-hoạt-động) · [Giao diện](#giao-diện-thực-tế) · [Tính năng](#tính-năng-nổi-bật) · [Cài đặt nhanh](#cài-đặt-nhanh) · [Chi tiết kỹ thuật](#chi-tiết-kỹ-thuật)

</div>

---

## 3 chế độ hoạt động

| Chế độ | Nguồn âm thanh | Đường truyền tín hiệu | Phù hợp khi |
|---|---|---|---|
| **Toàn hệ thống (1 chạm)** | Chrome, Spotify, YouTube, Game... | Windows Mixer → VB-CABLE → 64-bit DSP → WASAPI Exclusive | Nghe & xem hằng ngày toàn máy |
| **Mode D1 — Native Bit-Perfect** | File nhạc trên máy (FLAC, WAV, AIFF...) | Decoder → WASAPI Exclusive (khóa rate gốc, tắt DSP) | Nghe lossless thuần khiết, không qua Windows Mixer & VB-CABLE |
| **Mode D2 — Direct Hi-Res DSP** | File nhạc trên máy (FLAC, WAV, MP3, M4A...) | Decoder `f64` → 64-bit DSP → WASAPI Exclusive | Phát file trực tiếp nhưng vẫn chỉnh EQ / Loudness / Crossfeed |

> [!NOTE]
> Chế độ **Toàn hệ thống (Tab 1)** đi qua Windows Shared Mixer trước khi vào VB-CABLE nên không phải bit-perfect toàn tuyến. Để phát nguyên bản không qua Mixer, hãy dùng **Mode D1 (Tab 2)**.

> [!WARNING]
> **Mode D1** bỏ qua hoàn toàn âm lượng số để giữ bit-exact. Hãy **giảm âm lượng phần cứng trên DAC / ampli / tai nghe** trước khi bấm phát.

---

## Giao diện thực tế

| Tab 1 — Toàn hệ thống (64-bit DSP) | Tab 2 — Phát trực tiếp (Mode D1 Bit-Perfect) |
|---|---|
| ![PureAudio Tab 1 - Toàn hệ thống](assets/screenshot-system-dsp.png) | ![PureAudio Tab 2 - Phát trực tiếp Mode D](assets/screenshot-direct-player.png) |

---

## Tính năng nổi bật

- **Lõi DSP 64-bit Float (`f64`):** Mastering 3-Band Tone (`Linear-Phase FIR 4096 taps`), AutoEq (`.txt`), Dynamic Loudness ISO 226, BS2B Crossfeed phẳng pha, True-Peak Limiter `-0.3 dBTP` và TPDF Dither.
- **WASAPI Exclusive & Auto Sample Rate:** Ưu tiên PCM 24/32-bit ở ngõ ra, bỏ qua Windows Shared Mixer phía render và nhận diện OEM APO trong registry (Nahimic, Dolby, DTS, MaxxAudio, Sonic Studio, B&O).
- **So sánh A/B đồng bộ độ trễ:** Chuyển nhanh giữa âm gốc và âm đã chỉnh không lệch nhịp, tự cân bằng âm lượng (gồm cả `preamp` của AutoEq).
- **Giải mã thuần Rust (`symphonia 0.5`):** Mở trực tiếp `.flac`, `.wav`/`.wave`, `.aif`/`.aiff`, `.alac`, `.mp3`, `.m4a`, `.aac`, `.ogg`/`.oga`, `.mka` *(tùy codec được `symphonia 0.5` hỗ trợ bên trong container)*.
- **An toàn phần cứng & khôi phục sự cố:** Tự lưu/khôi phục riêng `eConsole`, `eMultimedia` & `eCommunications` (trả lại mức âm lượng trước rồi mới chuyển loa mặc định) tại `%APPDATA%\PureAudio\`, không tự ý bỏ mute của người dùng.
- **Thu âm không phụ thuộc quyền Mic:** Tab 1 bắt tín hiệu bằng **WASAPI Loopback** trực tiếp trên `CABLE Input` (không lệ thuộc Microphone Privacy hay trạng thái `CABLE Output`).
- **Nhẹ & chạy độc lập:** Một file `.exe` duy nhất (`~8.5 MB`), giao diện **Windows 11 Fluent Dark** (`egui`) responsive kèm phổ FFT 64 băng tần & thanh VU stereo, không cần cài .NET hay Rust.

---

## Cài đặt nhanh

1. Tải `PureAudio.exe` (hoặc `.zip`) tại **[GitHub Releases](https://github.com/Duc1011/pure-audio/releases/latest)**.
2. *(Chỉ cần nếu dùng **Tab 1 — Toàn hệ thống**)* Cài [VB-Audio Virtual Cable](https://vb-audio.com/Cable/) bằng quyền **Administrator** (1 lần duy nhất). **Tab 2 (Mode D) dùng ngay, không cần VB-CABLE.**
3. Mở **`PureAudio.exe`**, chọn chế độ và bấm kích hoạt. Khi tắt hoặc đóng app, thiết bị mặc định của Windows sẽ tự động khôi phục.

---

## Chi tiết kỹ thuật

<details>
<summary><strong>Thông số DSP, độ trễ & lưu ý vận hành</strong></summary>

- **3-Band Mastering (`Linear-Phase FIR 4096 taps`):** `BASS` 85 Hz (Low-Shelf, Q 0.71) · `VOCAL` 2.2 kHz (Peaking, Q 0.90) · `TREBLE` 9.5 kHz (High-Shelf, Q 0.71) · hỗ trợ chồng AutoEq `.txt`.
- **Độ trễ cố định (Zero-Gap Crossfade 20 ms):** Chế độ DSP live giữ độ trễ cố định ~**55,6 ms** ở 48 kHz (`2669` mẫu, kể cả khi tắt FIR/Limiter) để bật/tắt trực tiếp không gây hụt âm, lặp mẫu hay lệch pha khi đi qua mốc `85%` Loudness.
- **Dự trữ chống đứt tiếng:** Cả Tab 1 và Mode D1/D2 luôn giữ sẵn khoảng **120 ms** âm thanh trong hàng chờ của card, nên máy khựng trong chốc lát không làm đứt tiếng. Riêng Tab 1, nếu máy khựng lâu hơn mức đó thì phần dự trữ tự tăng (tối đa 240 ms) cho đến khi tắt Tab 1. Tổng độ trễ của Tab 1 vì vậy khoảng **0,18 giây**. Cân nhắc khi dùng cho game/video nhạy độ trễ.
- **Resampler & Limiter:** `rubato::FftFixedIn<f64>` (pass-through khi trùng sample rate, tự chặn tỷ lệ vượt ngân sách bộ nhớ) · BS.1770-4 True-Peak Limiter `8×24` polyphase sinc + lookahead hold envelope (`-0.3 dBTP`) · TPDF Dither áp dụng đúng 1 lần tại bước lượng tử hóa cuối (`2^(N-1)`).
- **Chuyển D1 ↔ D2 khi đang phát:** App mở lại phiên WASAPI Exclusive tại vị trí hiện tại (không zero-gap) để tái đàm phán đúng định dạng phần cứng.
- **Định dạng Mode D:** Mode D1 khóa đúng sample rate gốc và không cắt cụt bit-depth (`16 → 16/24/32`, `24 → 24/32`, `32 → 32`); Mode D2 giữ nguyên đường `f64`, tự fallback `[192, 176.4, 96, 88.2, 48, 44.1] kHz` khi DAC không hỗ trợ rate gốc.
- **Dữ liệu người dùng:** Lưu cấu hình (`config.json`) và trạng thái phục hồi (`recovery_state.json`) tại `%APPDATA%\PureAudio\`.

</details>

<details>
<summary><strong>Sơ đồ đường truyền & cấu trúc mã nguồn</strong></summary>

```text
[Tab 1 — Toàn hệ thống]
Windows Apps ─▶ VB-CABLE Input ─▶ (WASAPI Loopback) ─▶ PureAudio 64-bit DSP ─▶ WASAPI Exclusive ─▶ Tai nghe / USB DAC

[Tab 2 — Mode D (Không qua VB-CABLE)]
File nhạc ─▶ Symphonia 0.5 ─┬─ D1 (Native Bit-Perfect) ─▶ WASAPI Exclusive ─▶ Tai nghe / USB DAC
                            └─ D2 (Direct Hi-Res DSP)  ─▶ 64-bit DSP ─▶ WASAPI Exclusive
```

```text
pure-audio/
├── .github/workflows/       # CI (test + strict clippy) & Release tự động
├── assets/                  # logo.png, PureAudio.ico (nhúng qua build.rs) & screenshots
└── src/
    ├── main.rs              # Điểm vào ứng dụng & CLI --probe
    ├── ui.rs                # Giao diện Windows 11 Fluent Dark (eframe/egui)
    ├── audio/               # devices.rs (APO, IPolicyConfig), wasapi_engine.rs, loopback_feed.rs
    ├── dsp/                 # mod.rs, fir_eq.rs, resampler.rs, crossfeed.rs, limiter.rs, spectrum.rs
    └── player/              # mod.rs, decoder.rs (Symphonia), engine.rs (D1 / D2)
```

</details>

---

## Build từ mã nguồn

Yêu cầu: Windows 10/11 (64-bit), Rust toolchain (MSVC) và Visual Studio Build Tools (C++).

```powershell
cargo test --locked
cargo build --release --locked
.\target\release\pure-audio.exe --probe
```

---

## Giấy phép

Phát hành theo giấy phép **MIT** — xem chi tiết tại [LICENSE](LICENSE).
