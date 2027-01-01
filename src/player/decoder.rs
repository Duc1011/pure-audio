use crate::dsp::SampleQuantization;
use crate::player::{TrackInfo, SUPPORTED_AUDIO_EXTENSIONS};
use std::fs::File;
use std::path::Path;
use symphonia::core::audio::{AudioBufferRef, Channels, Signal};
use symphonia::core::codecs::{
    CodecParameters, CodecType, Decoder, DecoderOptions, CODEC_TYPE_AAC, CODEC_TYPE_ADPCM_G722,
    CODEC_TYPE_ADPCM_G726, CODEC_TYPE_ADPCM_G726LE, CODEC_TYPE_ADPCM_IMA_QT,
    CODEC_TYPE_ADPCM_IMA_WAV, CODEC_TYPE_ADPCM_MS, CODEC_TYPE_ALAC, CODEC_TYPE_FLAC,
    CODEC_TYPE_MP1, CODEC_TYPE_MP2, CODEC_TYPE_MP3, CODEC_TYPE_OPUS, CODEC_TYPE_PCM_F32BE,
    CODEC_TYPE_PCM_F32LE, CODEC_TYPE_PCM_F64BE, CODEC_TYPE_PCM_F64LE, CODEC_TYPE_PCM_S16BE,
    CODEC_TYPE_PCM_S16LE, CODEC_TYPE_PCM_S24BE, CODEC_TYPE_PCM_S24LE, CODEC_TYPE_PCM_S32BE,
    CODEC_TYPE_PCM_S32LE, CODEC_TYPE_PCM_S8, CODEC_TYPE_PCM_U16BE, CODEC_TYPE_PCM_U16LE,
    CODEC_TYPE_PCM_U24BE, CODEC_TYPE_PCM_U24LE, CODEC_TYPE_PCM_U32BE, CODEC_TYPE_PCM_U32LE,
    CODEC_TYPE_PCM_U8, CODEC_TYPE_VORBIS,
};
use symphonia::core::errors::{Error as SymphoniaError, SeekErrorKind};
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo};
use symphonia::core::io::{MediaSource, MediaSourceStream};
use symphonia::core::meta::{MetadataOptions, StandardTagKey};
use symphonia::core::probe::{Hint, ProbeResult};
use symphonia::core::units::{Time, TimeBase};
use symphonia::default::{get_codecs, get_probe};

fn ext_lowercase(path: &Path) -> String {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default()
}

fn is_float_pcm_codec(codec: CodecType) -> bool {
    matches!(
        codec,
        CODEC_TYPE_PCM_F32LE
            | CODEC_TYPE_PCM_F32BE
            | CODEC_TYPE_PCM_F64LE
            | CODEC_TYPE_PCM_F64BE
    )
}

fn codec_label_and_lossless(codec: CodecType, ext: &str) -> (String, bool) {
    match codec {
        CODEC_TYPE_FLAC => ("FLAC".to_string(), true),
        CODEC_TYPE_ALAC => ("ALAC".to_string(), true),
        CODEC_TYPE_PCM_S8
        | CODEC_TYPE_PCM_U8
        | CODEC_TYPE_PCM_S16LE
        | CODEC_TYPE_PCM_S16BE
        | CODEC_TYPE_PCM_U16LE
        | CODEC_TYPE_PCM_U16BE
        | CODEC_TYPE_PCM_S24LE
        | CODEC_TYPE_PCM_S24BE
        | CODEC_TYPE_PCM_U24LE
        | CODEC_TYPE_PCM_U24BE
        | CODEC_TYPE_PCM_S32LE
        | CODEC_TYPE_PCM_S32BE
        | CODEC_TYPE_PCM_U32LE
        | CODEC_TYPE_PCM_U32BE
        | CODEC_TYPE_PCM_F32LE
        | CODEC_TYPE_PCM_F32BE
        | CODEC_TYPE_PCM_F64LE
        | CODEC_TYPE_PCM_F64BE => {
            if ext == "aif" || ext == "aiff" {
                ("AIFF".to_string(), true)
            } else {
                ("WAV".to_string(), true)
            }
        }
        CODEC_TYPE_MP3 => ("MP3".to_string(), false),
        CODEC_TYPE_AAC => ("AAC".to_string(), false),
        CODEC_TYPE_VORBIS => ("Vorbis".to_string(), false),
        CODEC_TYPE_OPUS => ("Opus".to_string(), false),
        CODEC_TYPE_MP1 => ("MP1".to_string(), false),
        CODEC_TYPE_MP2 => ("MP2".to_string(), false),
        CODEC_TYPE_ADPCM_G722
        | CODEC_TYPE_ADPCM_G726
        | CODEC_TYPE_ADPCM_G726LE
        | CODEC_TYPE_ADPCM_IMA_QT
        | CODEC_TYPE_ADPCM_IMA_WAV
        | CODEC_TYPE_ADPCM_MS => ("ADPCM".to_string(), false),
        _ => {
            let label = if !ext.is_empty() {
                ext.to_ascii_uppercase()
            } else {
                "Audio".to_string()
            };
            (label, false)
        }
    }
}

fn infer_bits_per_sample(params: &CodecParameters, is_lossless: bool) -> u16 {
    if let Some(bps) = params.bits_per_sample {
        if (1..=32).contains(&bps) {
            return bps as u16;
        }
    }
    if is_lossless {
        if let Some(coded) = params.bits_per_coded_sample {
            if matches!(coded, 8 | 16 | 20 | 24 | 32) {
                return coded as u16;
            }
        }
        match params.codec {
            CODEC_TYPE_PCM_S8 | CODEC_TYPE_PCM_U8 => 8,
            CODEC_TYPE_PCM_S16LE
            | CODEC_TYPE_PCM_S16BE
            | CODEC_TYPE_PCM_U16LE
            | CODEC_TYPE_PCM_U16BE => 16,
            CODEC_TYPE_PCM_S24LE
            | CODEC_TYPE_PCM_S24BE
            | CODEC_TYPE_PCM_U24LE
            | CODEC_TYPE_PCM_U24BE => 24,
            CODEC_TYPE_PCM_S32LE
            | CODEC_TYPE_PCM_S32BE
            | CODEC_TYPE_PCM_U32LE
            | CODEC_TYPE_PCM_U32BE
            | CODEC_TYPE_PCM_F32LE
            | CODEC_TYPE_PCM_F32BE
            | CODEC_TYPE_PCM_F64LE
            | CODEC_TYPE_PCM_F64BE => 32,
            _ => 16,
        }
    } else {
        // Lossy codecs decode to float; convert to 24-bit integer container for D1 fallback.
        24
    }
}

/// Returns the integer packing bit depth used for `pack_bit_perfect_pcm` (`16`, `24`, or `32`).
pub fn effective_pack_bits(bits_per_sample: u16) -> u16 {
    if bits_per_sample <= 16 {
        16
    } else if bits_per_sample <= 24 {
        24
    } else {
        32
    }
}

/// Pure eligibility check for bit-exact stereo D1 playback.
pub fn is_track_bit_perfect_eligible(
    track: &TrackInfo,
    is_float_source: bool,
    negotiated_rate: u32,
    negotiated_bits: u16,
    pack_bits: u16,
) -> bool {
    track.is_lossless
        && !is_float_source
        && track.channels == 2
        && track.sample_rate == negotiated_rate
        && negotiated_bits >= pack_bits
}

#[derive(Debug, Default)]
struct AiffLayout {
    pcm_frames: Option<u64>,
    reorder: Option<CommMove>,
}

// Symphonia stops parsing headers at the first SSND. Expose a seekable view
// [prefix, COMM, SSND + intervening chunks, suffix] without copying audio.
#[derive(Debug)]
struct CommMove {
    sound: u64,
    comm: u64,
    comm_end: u64, // Includes IFF padding.
}

struct AiffSource {
    file: File,
    layout: CommMove,
    pos: u64,
    len: u64,
    physical: u64,
}

impl MediaSource for AiffSource {
    fn is_seekable(&self) -> bool {
        true
    }

    fn byte_len(&self) -> Option<u64> {
        Some(self.len)
    }
}

impl std::io::Seek for AiffSource {
    fn seek(&mut self, from: std::io::SeekFrom) -> std::io::Result<u64> {
        use std::io::{Error, ErrorKind, SeekFrom};
        self.pos = match from {
            SeekFrom::Start(pos) => Some(pos),
            SeekFrom::Current(offset) => self.pos.checked_add_signed(offset),
            SeekFrom::End(offset) => self.len.checked_add_signed(offset),
        }
        .ok_or_else(|| Error::new(ErrorKind::InvalidInput, "Vị trí seek AIFF không hợp lệ"))?;
        Ok(self.pos)
    }
}

impl std::io::Read for AiffSource {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        use std::io::{Seek, SeekFrom};
        let p = self.pos;
        if p >= self.len || buf.is_empty() {
            return Ok(0);
        }
        let m = &self.layout;
        let width = m.comm_end - m.comm;
        let (src, end) = if p < m.sound {
            (p, m.sound)
        } else if p < m.sound + width {
            (m.comm + (p - m.sound), m.sound + width)
        } else if p < m.comm_end {
            (p - width, m.comm_end)
        } else {
            (p, self.len)
        };
        if self.physical != src {
            self.physical = self.file.seek(SeekFrom::Start(src))?;
        }
        let limit = (end - p).min(buf.len() as u64) as usize;
        let n = self.file.read(&mut buf[..limit])?;
        self.physical += n as u64;
        self.pos += n as u64;
        Ok(n)
    }
}

// Symphonia 0.5.5 counts SSND's offset and blockSize fields as audio.
// Read only fixed-size headers, skipping unknown chunks and their IFF pad byte.
fn aiff_layout(file: &mut File) -> std::io::Result<AiffLayout> {
    use std::io::{Error, ErrorKind, Read, Seek, SeekFrom};
    let invalid = |msg| Error::new(ErrorKind::InvalidData, msg);
    let validate_comm_ssnd = |(frames, stride): (u64, u64), (ssnd_size, prefix): (u64, u64)| {
        if stride == 0 {
            return Err(invalid("SSND hoặc kích thước frame không hợp lệ"));
        }
        let needed = frames
            .checked_mul(stride)
            .and_then(|b| b.checked_add(prefix))
            .ok_or_else(|| invalid("Kích thước dữ liệu AIFF bị tràn số"))?;
        if needed > ssnd_size {
            return Err(invalid("File AIFF bị cắt cụt: SSND ngắn hơn COMM"));
        }
        Ok(Some(frames))
    };
    let mut header = [0; 12];
    if let Err(e) = file.read_exact(&mut header) {
        return if e.kind() == ErrorKind::UnexpectedEof { Ok(AiffLayout::default()) } else { Err(e) };
    }
    if &header[..4] != b"FORM"
        || !matches!(&header[8..], b"AIFF" | b"AIFC")
    {
        return Ok(AiffLayout::default());
    }
    let end = 8 + u64::from(u32::from_be_bytes(header[4..8].try_into().unwrap()));
    let mut pos = 12;
    let mut comm_start = 0;
    let mut comm_end = 0;
    let mut sound_start = 0;
    let mut fixed_pcm = true;
    let mut comm: Option<(u64, u64)> = None;
    let mut ssnd: Option<(u64, u64)> = None;
    // A truncated payload may end before trailing metadata. Leave the PCM
    // shortfall to the decoder so it can report the frames actually read.
    let scan_end = end.min(file.metadata()?.len());
    while pos + 8 <= scan_end {
        let start = pos;
        file.seek(SeekFrom::Start(pos))?;
        let mut chunk = [0; 8];
        file.read_exact(&mut chunk)?;
        let size = u64::from(u32::from_be_bytes(chunk[4..].try_into().unwrap()));
        pos += 8 + size;
        if pos > end {
            return Err(invalid("Chunk AIFF vượt giới hạn FORM"));
        }
        match &chunk[..4] {
            b"COMM" => {
                if pos + (size & 1) > scan_end {
                    return Err(invalid("File AIFF bị cắt cụt: thiếu dữ liệu hoặc byte đệm COMM"));
                }
                if size < 18 || comm.is_some() {
                    return Err(invalid("COMM không hợp lệ"));
                }
                let mut data = [0; 22];
                if &header[8..] == b"AIFC" {
                    if size < 22 {
                        return Err(invalid("COMM AIFC không hợp lệ"));
                    }
                    file.read_exact(&mut data)?;
                    if !matches!(&data[18..], b"NONE" | b"twos" | b"sowt" | b"fl32" | b"FL32" | b"fl64" | b"FL64") {
                        fixed_pcm = false; // Still scan all chunks for duplicates.
                    }
                } else {
                    file.read_exact(&mut data[..8])?;
                }
                let channels = u64::from(u16::from_be_bytes([data[0], data[1]]));
                let frames = u64::from(u32::from_be_bytes(data[2..6].try_into().unwrap()));
                let bits = u64::from(u16::from_be_bytes([data[6], data[7]]));
                comm = Some((frames, channels * bits.div_ceil(8)));
                comm_start = start;
                comm_end = pos + (size & 1);
            }
            b"SSND" => {
                if ssnd.is_some() {
                    return Err(invalid("File AIFF có nhiều khối SSND"));
                }
                if size < 8 {
                    return Err(invalid("SSND quá ngắn"));
                }
                let mut offset = [0; 4];
                file.read_exact(&mut offset)?;
                let prefix = 8 + u64::from(u32::from_be_bytes(offset));
                ssnd = Some((size, prefix));
                sound_start = start;
            }
            _ => {}
        }
        pos += size & 1;
    }
    let c = comm.ok_or_else(|| invalid("Thiếu COMM trong AIFF"))?;
    let s = ssnd.ok_or_else(|| invalid("Không tìm thấy SSND trong AIFF"))?;
    let pcm_frames = if fixed_pcm {
        validate_comm_ssnd(c, s)?
    } else {
        None
    };
    Ok(AiffLayout {
        pcm_frames,
        reorder: (sound_start < comm_start).then_some(CommMove {
            sound: sound_start,
            comm: comm_start,
            comm_end,
        }),
    })
}

/// Upper bound on accepted audio sample rate (768 kHz DXD/PCM) so crafted headers
/// cannot trigger multi-gigabyte ring-buffer allocations in `DirectPlayerEngine`.
const MAX_SUPPORTED_SAMPLE_RATE: u32 = 768_000;

struct ProbedSource {
    probe: ProbeResult,
    aiff_frames: Option<u64>,
    native_flac_total_samples: Option<u64>,
}

/// Maximum number of stacked leading ID3v2 tags skipped before reading `fLaC`.
/// Files with more than `MAX_LEADING_ID3V2_TAGS` stacked ID3v2 headers intentionally
/// skip `STREAMINFO.total_samples` EOF validation (`Ok(None)`).
const MAX_LEADING_ID3V2_TAGS: usize = 4;

/// Reads `STREAMINFO.total_samples` directly from a native FLAC stream (`fLaC`, optionally
/// preceded by up to `MAX_LEADING_ID3V2_TAGS` ID3v2 tag headers). Returns `Ok(None)` for
/// non-native-FLAC containers (WAV, AIFF, Ogg-FLAC, Matroska, MP3...), when more than
/// `MAX_LEADING_ID3V2_TAGS` leading ID3v2 headers precede `fLaC`, or when `total_samples == 0`.
fn native_flac_total_samples(file: &mut File) -> std::io::Result<Option<u64>> {
    use std::io::{ErrorKind, Read, Seek, SeekFrom};
    file.rewind()?;
    let mut magic = [0u8; 4];
    match file.read_exact(&mut magic) {
        Ok(()) => {}
        Err(e) if e.kind() == ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    for _ in 0..MAX_LEADING_ID3V2_TAGS {
        if &magic[..3] != b"ID3" {
            break;
        }
        let mut rest = [0u8; 6];
        match file.read_exact(&mut rest) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::UnexpectedEof => return Ok(None),
            Err(e) => return Err(e),
        }
        // ID3v2 header bytes 6..10 hold a 28-bit syncsafe size (MSB of each byte must be 0).
        if rest[2..6].iter().any(|&b| b & 0x80 != 0) {
            return Ok(None);
        }
        let tag_size = (u64::from(rest[2]) << 21)
            | (u64::from(rest[3]) << 14)
            | (u64::from(rest[4]) << 7)
            | u64::from(rest[5]);
        let footer = if rest[1] & 0x10 != 0 { 10 } else { 0 };
        file.seek(SeekFrom::Current((tag_size + footer) as i64))?;
        match file.read_exact(&mut magic) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::UnexpectedEof => return Ok(None),
            Err(e) => return Err(e),
        }
    }
    if &magic != b"fLaC" {
        return Ok(None);
    }
    let mut blk_hdr = [0u8; 4];
    match file.read_exact(&mut blk_hdr) {
        Ok(()) => {}
        Err(e) if e.kind() == ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let block_type = blk_hdr[0] & 0x7F;
    let block_len = u32::from_be_bytes([0, blk_hdr[1], blk_hdr[2], blk_hdr[3]]);
    if block_type != 0 || block_len != 34 {
        return Ok(None);
    }
    let mut streaminfo = [0u8; 34];
    match file.read_exact(&mut streaminfo) {
        Ok(()) => {}
        Err(e) if e.kind() == ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let total_samples = (u64::from(streaminfo[13] & 0x0F) << 32)
        | u64::from(u32::from_be_bytes([
            streaminfo[14],
            streaminfo[15],
            streaminfo[16],
            streaminfo[17],
        ]));
    Ok((total_samples > 0).then_some(total_samples))
}

fn open_probed(path: &Path) -> Result<ProbedSource, String> {
    use std::io::Seek;
    let mut file = File::open(path)
        .map_err(|e| format!("Không mở được file '{}': {e}", path.display()))?;
    let layout = aiff_layout(&mut file).map_err(|e| e.to_string())?;
    let aiff_frames = layout.pcm_frames;
    let native_flac_total_samples = if aiff_frames.is_none() && layout.reorder.is_none() {
        native_flac_total_samples(&mut file).map_err(|e| e.to_string())?
    } else {
        None
    };
    file.rewind().map_err(|e| e.to_string())?;
    let source: Box<dyn MediaSource> = if let Some(reorder) = layout.reorder {
        let len = file.metadata().map_err(|e| e.to_string())?.len();
        Box::new(AiffSource {
            file,
            layout: reorder,
            pos: 0,
            len,
            physical: 0,
        })
    } else {
        Box::new(file)
    };
    let mss = MediaSourceStream::new(source, Default::default());

    let mut hint = Hint::new();
    let ext = ext_lowercase(path);
    if !ext.is_empty() {
        hint.with_extension(&ext);
    }

    get_probe()
        .format(
            &hint,
            mss,
            &FormatOptions::default(),
            &MetadataOptions::default(),
        )
        .map(|probe| ProbedSource {
            probe,
            aiff_frames,
            native_flac_total_samples,
        })
        .map_err(|e| format!("Không nhận diện được định dạng '{}': {e}", path.display()))
}

fn extract_title(probed: &mut ProbeResult, path: &Path) -> String {
    let mut title: Option<String> = None;

    if let Some(meta_rev) = probed.format.metadata().current() {
        for tag in meta_rev.tags() {
            if tag.std_key == Some(StandardTagKey::TrackTitle) {
                let s = tag.value.to_string().trim().to_string();
                if !s.is_empty() {
                    title = Some(s);
                    break;
                }
            }
        }
    }

    if title.is_none() {
        if let Some(probed_meta) = probed.metadata.get() {
            if let Some(meta_rev) = probed_meta.current() {
                for tag in meta_rev.tags() {
                    if tag.std_key == Some(StandardTagKey::TrackTitle) {
                        let s = tag.value.to_string().trim().to_string();
                        if !s.is_empty() {
                            title = Some(s);
                            break;
                        }
                    }
                }
            }
        }
    }

    title.unwrap_or_else(|| {
        path.file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "Unknown Track".to_string())
    })
}

fn build_track_info(probed: &mut ProbeResult, path: &Path, aiff_frames: Option<u64>) -> Result<(TrackInfo, u32, Option<TimeBase>, bool), String> {
    let track = probed
        .format
        .default_track()
        .or_else(|| probed.format.tracks().first())
        .ok_or_else(|| format!("Không tìm thấy track âm thanh trong '{}'", path.display()))?;

    let track_id = track.id;
    let params = &track.codec_params;
    let sample_rate = params
        .sample_rate
        .ok_or_else(|| format!("Thiếu sample rate trong '{}'", path.display()))?;
    if sample_rate == 0 || sample_rate > MAX_SUPPORTED_SAMPLE_RATE {
        return Err(format!(
            "Sample rate không hợp lệ ({sample_rate} Hz, hỗ trợ 1..={MAX_SUPPORTED_SAMPLE_RATE} Hz) trong '{}'",
            path.display()
        ));
    }

    let channels = params
        .channels
        .map(|c| c.count() as u16)
        .unwrap_or(0);
    let ext = ext_lowercase(path);
    let (codec, is_lossless) = codec_label_and_lossless(params.codec, &ext);
    let is_float_source = !is_lossless || is_float_pcm_codec(params.codec);
    let bits_per_sample = infer_bits_per_sample(params, is_lossless);
    let time_base = params.time_base;

    let duration_secs = match (aiff_frames.or(params.n_frames), time_base) {
        (Some(n_frames), Some(tb)) => {
            let t = tb.calc_time(n_frames);
            (t.seconds as f64 + t.frac).max(0.0)
        }
        (Some(n_frames), None) => (n_frames as f64 / sample_rate as f64).max(0.0),
        _ => 0.0,
    };

    let title = extract_title(probed, path);

    let info = TrackInfo {
        path: path.to_path_buf(),
        title,
        codec,
        sample_rate,
        bits_per_sample,
        channels,
        duration_secs,
        is_lossless,
    };
    Ok((info, track_id, time_base, is_float_source))
}

/// Fast metadata probe without decoding the whole file.
pub fn probe_track(path: &Path) -> Result<TrackInfo, String> {
    let mut probed = open_probed(path)?;
    let (info, _, _, _) = build_track_info(&mut probed.probe, path, probed.aiff_frames)?;
    Ok(info)
}

/// Scans a directory for supported audio files, probes their metadata, and sorts by filename.
pub fn scan_folder_tracks(dir: &Path) -> Vec<TrackInfo> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut paths: Vec<_> = entries
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| {
            p.is_file() && {
                let ext = ext_lowercase(p);
                SUPPORTED_AUDIO_EXTENSIONS.iter().any(|&s| s == ext)
            }
        })
        .collect();
    paths.sort_by(|a, b| {
        let na = a.file_name().map(|s| s.to_string_lossy().to_ascii_lowercase());
        let nb = b.file_name().map(|s| s.to_string_lossy().to_ascii_lowercase());
        na.cmp(&nb)
    });

    paths
        .into_iter()
        .filter_map(|p| probe_track(&p).ok())
        .collect()
}

/// Packs signed integer stereo `i32` samples into WASAPI Exclusive byte format without
/// ever truncating bit depth.
pub fn pack_bit_perfect_pcm(
    interleaved_i32: &[i32],
    src_bits: u16,
    quant: SampleQuantization,
    dst_bytes: &mut [u8],
) -> Result<(), String> {
    let pack_bits = effective_pack_bits(src_bits);
    let sample_count = interleaved_i32.len();

    match pack_bits {
        16 => match quant {
            SampleQuantization::Pcm16 => {
                let needed = sample_count * 2;
                if dst_bytes.len() < needed {
                    return Err("Buffer đích quá nhỏ cho Pcm16".to_string());
                }
                for (i, &v) in interleaved_i32.iter().enumerate() {
                    let b = (v as i16).to_le_bytes();
                    let off = i * 2;
                    dst_bytes[off..off + 2].copy_from_slice(&b);
                }
                Ok(())
            }
            SampleQuantization::Pcm24In32 | SampleQuantization::Pcm32 => {
                let needed = sample_count * 4;
                if dst_bytes.len() < needed {
                    return Err("Buffer đích quá nhỏ cho 32-bit container".to_string());
                }
                for (i, &v) in interleaved_i32.iter().enumerate() {
                    let b = (v << 16).to_le_bytes();
                    let off = i * 4;
                    dst_bytes[off..off + 4].copy_from_slice(&b);
                }
                Ok(())
            }
            SampleQuantization::Pcm24Packed => {
                let needed = sample_count * 3;
                if dst_bytes.len() < needed {
                    return Err("Buffer đích quá nhỏ cho Pcm24Packed".to_string());
                }
                for (i, &v) in interleaved_i32.iter().enumerate() {
                    let b = (v << 8).to_le_bytes();
                    let off = i * 3;
                    dst_bytes[off..off + 3].copy_from_slice(&b[0..3]);
                }
                Ok(())
            }
        },
        24 => match quant {
            SampleQuantization::Pcm24In32 | SampleQuantization::Pcm32 => {
                let needed = sample_count * 4;
                if dst_bytes.len() < needed {
                    return Err("Buffer đích quá nhỏ cho 24-in-32/32-bit PCM".to_string());
                }
                for (i, &v) in interleaved_i32.iter().enumerate() {
                    let b = (v << 8).to_le_bytes();
                    let off = i * 4;
                    dst_bytes[off..off + 4].copy_from_slice(&b);
                }
                Ok(())
            }
            SampleQuantization::Pcm24Packed => {
                let needed = sample_count * 3;
                if dst_bytes.len() < needed {
                    return Err("Buffer đích quá nhỏ cho Pcm24Packed".to_string());
                }
                for (i, &v) in interleaved_i32.iter().enumerate() {
                    let b = v.to_le_bytes();
                    let off = i * 3;
                    dst_bytes[off..off + 3].copy_from_slice(&b[0..3]);
                }
                Ok(())
            }
            SampleQuantization::Pcm16 => Err(
                "Từ chối cắt giảm bit (truncate) từ nguồn 24-bit xuống đầu ra 16-bit ở chế độ Bit-Perfect."
                    .to_string(),
            ),
        },
        _ => match quant {
            SampleQuantization::Pcm32 => {
                let needed = sample_count * 4;
                if dst_bytes.len() < needed {
                    return Err("Buffer đích quá nhỏ cho Pcm32".to_string());
                }
                for (i, &v) in interleaved_i32.iter().enumerate() {
                    let b = v.to_le_bytes();
                    let off = i * 4;
                    dst_bytes[off..off + 4].copy_from_slice(&b);
                }
                Ok(())
            }
            SampleQuantization::Pcm24In32
            | SampleQuantization::Pcm24Packed
            | SampleQuantization::Pcm16 => Err(
                "Từ chối cắt giảm bit (truncate) từ nguồn 32-bit xuống đầu ra nhỏ hơn 32-bit ở chế độ Bit-Perfect."
                    .to_string(),
            ),
        },
    }
}

#[inline]
fn float_to_scaled_i32(sample: f64, pack_bits: u16) -> i32 {
    let clamped = sample.clamp(-1.0, 1.0);
    match pack_bits {
        16 => (clamped * 32_768.0).round().clamp(-32_768.0, 32_767.0) as i32,
        24 => (clamped * 8_388_608.0)
            .round()
            .clamp(-8_388_608.0, 8_388_607.0) as i32,
        _ => (clamped * 2_147_483_648.0)
            .round()
            .clamp(-2_147_483_648.0, 2_147_483_647.0) as i32,
    }
}

#[inline]
fn scale_s16_to_pack_bits(v: i32, pack_bits: u16) -> i32 {
    match pack_bits {
        16 => v,
        24 => v << 8,
        _ => v << 16,
    }
}

#[inline]
fn scale_s24_to_pack_bits(v: i32, pack_bits: u16) -> i32 {
    match pack_bits {
        16 => v >> 8,
        24 => v,
        _ => v << 8,
    }
}

#[inline]
fn scale_s32_to_pack_bits(v: i32, pack_bits: u16) -> i32 {
    match pack_bits {
        16 => v >> 16,
        24 => v >> 8,
        _ => v,
    }
}

#[inline]
fn scale_s8_to_pack_bits(v: i32, pack_bits: u16) -> i32 {
    match pack_bits {
        16 => v << 8,
        24 => v << 16,
        _ => v << 24,
    }
}

#[inline]
fn extract_i32_sample(buf: &AudioBufferRef<'_>, ch: usize, frame: usize, pack_bits: u16) -> i32 {
    match buf {
        AudioBufferRef::S16(b) => scale_s16_to_pack_bits(b.chan(ch)[frame] as i32, pack_bits),
        AudioBufferRef::S24(b) => scale_s24_to_pack_bits(b.chan(ch)[frame].inner(), pack_bits),
        AudioBufferRef::S32(b) => scale_s32_to_pack_bits(b.chan(ch)[frame], pack_bits),
        AudioBufferRef::S8(b) => scale_s8_to_pack_bits(b.chan(ch)[frame] as i32, pack_bits),
        AudioBufferRef::U8(b) => scale_s8_to_pack_bits((b.chan(ch)[frame] as i32) - 128, pack_bits),
        AudioBufferRef::U16(b) => {
            scale_s16_to_pack_bits((b.chan(ch)[frame] as i32) - 32_768, pack_bits)
        }
        AudioBufferRef::U24(b) => {
            scale_s24_to_pack_bits((b.chan(ch)[frame].inner() as i32) - 8_388_608, pack_bits)
        }
        AudioBufferRef::U32(b) => {
            let v = b.chan(ch)[frame].wrapping_sub(0x8000_0000) as i32;
            scale_s32_to_pack_bits(v, pack_bits)
        }
        AudioBufferRef::F32(b) => float_to_scaled_i32(b.chan(ch)[frame] as f64, pack_bits),
        AudioBufferRef::F64(b) => float_to_scaled_i32(b.chan(ch)[frame], pack_bits),
    }
}

fn channel_downmix_gains(ch_flag: Channels) -> (f64, f64) {
    use std::f64::consts::FRAC_1_SQRT_2;
    match ch_flag {
        Channels::FRONT_LEFT => (1.0, 0.0),
        Channels::FRONT_RIGHT => (0.0, 1.0),
        Channels::FRONT_CENTRE
        | Channels::REAR_CENTRE
        | Channels::TOP_CENTRE
        | Channels::TOP_FRONT_CENTRE
        | Channels::TOP_REAR_CENTRE
        | Channels::FRONT_CENTRE_HIGH => (FRAC_1_SQRT_2, FRAC_1_SQRT_2),
        Channels::LFE1 | Channels::LFE2 => (0.5, 0.5),
        Channels::REAR_LEFT
        | Channels::SIDE_LEFT
        | Channels::FRONT_LEFT_CENTRE
        | Channels::REAR_LEFT_CENTRE
        | Channels::FRONT_LEFT_WIDE
        | Channels::FRONT_LEFT_HIGH
        | Channels::TOP_FRONT_LEFT
        | Channels::TOP_REAR_LEFT => (FRAC_1_SQRT_2, 0.0),
        Channels::REAR_RIGHT
        | Channels::SIDE_RIGHT
        | Channels::FRONT_RIGHT_CENTRE
        | Channels::REAR_RIGHT_CENTRE
        | Channels::FRONT_RIGHT_WIDE
        | Channels::FRONT_RIGHT_HIGH
        | Channels::TOP_FRONT_RIGHT
        | Channels::TOP_REAR_RIGHT => (0.0, FRAC_1_SQRT_2),
        _ => (0.5, 0.5),
    }
}

/// Computes normalized `(left_gain, right_gain)` weights per channel using Symphonia's channel mask
/// (falling back to standard 5.1/7.1 layout order when mask bits don't match `ch_count`).
pub fn downmix_matrix_for_channels(channels: Channels, ch_count: usize) -> Vec<(f64, f64)> {
    const FALLBACK_51_71: [Channels; 8] = [
        Channels::FRONT_LEFT,
        Channels::FRONT_RIGHT,
        Channels::FRONT_CENTRE,
        Channels::LFE1,
        Channels::REAR_LEFT,
        Channels::REAR_RIGHT,
        Channels::SIDE_LEFT,
        Channels::SIDE_RIGHT,
    ];
    let mut weights = Vec::with_capacity(ch_count);
    let flags: Vec<Channels> = channels.iter().collect();
    if flags.len() == ch_count {
        for flag in flags {
            weights.push(channel_downmix_gains(flag));
        }
    } else {
        for idx in 0..ch_count {
            let flag = FALLBACK_51_71
                .get(idx)
                .copied()
                .unwrap_or(Channels::FRONT_CENTRE);
            weights.push(channel_downmix_gains(flag));
        }
    }
    let sum_l: f64 = weights.iter().map(|(l, _)| l.abs()).sum();
    let sum_r: f64 = weights.iter().map(|(_, r)| r.abs()).sum();
    let norm = sum_l.max(sum_r).max(1.0);
    for (l, r) in &mut weights {
        *l /= norm;
        *r /= norm;
    }
    weights
}

/// Downmixes one multichannel frame into normalized stereo `[-1.0, 1.0]`, sanitizing non-finite values.
pub fn downmix_multichannel_frame_f64(samples: &[f64], weights: &[(f64, f64)]) -> (f64, f64) {
    let mut l = 0.0_f64;
    let mut r = 0.0_f64;
    for (&s, &(wl, wr)) in samples.iter().zip(weights.iter()) {
        let v = if s.is_finite() { s } else { 0.0 };
        l += v * wl;
        r += v * wr;
    }
    (l.clamp(-1.0, 1.0), r.clamp(-1.0, 1.0))
}

/// Sanitizes seek target seconds against `NaN`, `±Inf`, negative values, and track duration.
pub fn sanitize_seek_target(target_secs: f64, duration_secs: f64) -> f64 {
    let safe_dur = if duration_secs.is_finite() && duration_secs > 0.0 {
        duration_secs
    } else {
        0.0
    };
    let safe_target = if target_secs.is_nan() {
        0.0
    } else if target_secs.is_infinite() {
        if target_secs.is_sign_positive() {
            safe_dur
        } else {
            0.0
        }
    } else {
        target_secs
    };
    if safe_dur > 0.0 {
        safe_target.clamp(0.0, safe_dur)
    } else {
        safe_target.max(0.0)
    }
}

#[inline]
fn extract_f64_sample(buf: &AudioBufferRef<'_>, ch: usize, frame: usize) -> f64 {
    match buf {
        AudioBufferRef::S16(b) => (b.chan(ch)[frame] as f64) / 32_768.0,
        AudioBufferRef::S24(b) => (b.chan(ch)[frame].inner() as f64) / 8_388_608.0,
        AudioBufferRef::S32(b) => (b.chan(ch)[frame] as f64) / 2_147_483_648.0,
        AudioBufferRef::S8(b) => (b.chan(ch)[frame] as f64) / 128.0,
        AudioBufferRef::U8(b) => ((b.chan(ch)[frame] as f64) - 128.0) / 128.0,
        AudioBufferRef::U16(b) => ((b.chan(ch)[frame] as f64) - 32_768.0) / 32_768.0,
        AudioBufferRef::U24(b) => ((b.chan(ch)[frame].inner() as f64) - 8_388_608.0) / 8_388_608.0,
        AudioBufferRef::U32(b) => {
            let v = b.chan(ch)[frame].wrapping_sub(0x8000_0000) as i32;
            (v as f64) / 2_147_483_648.0
        }
        AudioBufferRef::F32(b) => {
            let v = b.chan(ch)[frame] as f64;
            if v.is_finite() { v } else { 0.0 }
        }
        AudioBufferRef::F64(b) => {
            let v = b.chan(ch)[frame];
            if v.is_finite() { v } else { 0.0 }
        }
    }
}

enum DecodeStep<T> {
    Ok(T),
    Skip,
    Reset,
}

fn classify_decode_result<T>(
    res: Result<T, SymphoniaError>,
    decode_errors: &mut u32,
) -> Result<DecodeStep<T>, String> {
    match res {
        Ok(v) => Ok(DecodeStep::Ok(v)),
        Err(SymphoniaError::DecodeError(_)) => {
            *decode_errors = decode_errors.saturating_add(1);
            Ok(DecodeStep::Skip)
        }
        Err(SymphoniaError::ResetRequired) => Ok(DecodeStep::Reset),
        Err(e) => Err(format!("Lỗi giải mã âm thanh: {e}")),
    }
}

pub struct TrackDecoder {
    pub info: TrackInfo,
    pub pack_bits: u16,
    pub is_float_source: bool,
    pub decode_errors: u32,
    pub had_non_stereo_frame: bool,
    format: Box<dyn FormatReader>,
    decoder: Box<dyn Decoder>,
    track_id: u32,
    time_base: Option<TimeBase>,
    skip_frames_after_seek: u64,
    seek_at_eof: bool,
    expected_pcm_frames: Option<u64>,
    /// Native FLAC `STREAMINFO.total_samples` (> 0). Checked only at EOF so an
    /// underestimated header never clips real decoded frames.
    expected_flac_min_frames: Option<u64>,
    current_pos_frames: u64,
    seek_origin_frames: u64,
}

/// Converts a demuxer timestamp to exact frames without floating-point rounding drift.
fn ts_to_exact_frames(ts: u64, tb: TimeBase, sample_rate: u32) -> u64 {
    if tb.numer == 1 && tb.denom == sample_rate {
        return ts;
    }
    if tb.denom == 0 {
        return 0;
    }
    let num = u128::from(ts)
        .saturating_mul(u128::from(tb.numer))
        .saturating_mul(u128::from(sample_rate));
    let den = u128::from(tb.denom);
    (num.saturating_add(den / 2) / den).min(u128::from(u64::MAX)) as u64
}

// Both decoders must skip the seek prefix before limiting the last packet.
// Symphonia may include bytes from the next metadata chunk in that packet.
fn pcm_window(frames: usize, skip: &mut u64, pos: u64, end: Option<u64>) -> Option<(usize, usize)> {
    let start = (*skip).min(frames as u64) as usize;
    *skip -= start as u64;
    let available = (frames - start) as u64;
    let count = end.map_or(available, |n| available.min(n.saturating_sub(pos)));
    (count > 0).then_some((start, start + count as usize))
}

impl TrackDecoder {
    pub fn open(path: &Path) -> Result<Self, String> {
        let mut probed = open_probed(path)?;
        let (info, track_id, time_base, is_float_source) =
            build_track_info(&mut probed.probe, path, probed.aiff_frames)?;
        let track = probed
            .probe
            .format
            .tracks()
            .iter()
            .find(|t| t.id == track_id)
            .ok_or_else(|| format!("Không tìm thấy track ID {track_id}"))?;

        let expected_pcm_frames = if info.is_lossless
            && matches!(info.codec.as_str(), "WAV" | "AIFF")
        {
            probed
                .aiff_frames
                .or_else(|| track.codec_params.n_frames.filter(|&n| n > 0))
        } else {
            None
        };
        let expected_flac_min_frames = if track.codec_params.codec == CODEC_TYPE_FLAC {
            probed.native_flac_total_samples
        } else {
            None
        };

        let decoder = get_codecs()
            .make(&track.codec_params, &DecoderOptions::default())
            .map_err(|e| format!("Không khởi tạo được bộ giải mã {}: {e}", info.codec))?;

        let pack_bits = effective_pack_bits(info.bits_per_sample);

        Ok(Self {
            info,
            pack_bits,
            is_float_source,
            decode_errors: 0,
            had_non_stereo_frame: false,
            format: probed.probe.format,
            decoder,
            track_id,
            time_base,
            skip_frames_after_seek: 0,
            seek_at_eof: false,
            expected_pcm_frames,
            expected_flac_min_frames,
            current_pos_frames: 0,
            seek_origin_frames: 0,
        })
    }

    pub fn seek(&mut self, target_secs: f64) -> Result<f64, String> {
        let clamped = sanitize_seek_target(target_secs, self.info.duration_secs);
        let whole = clamped.floor() as u64;
        let frac = (clamped - (whole as f64)).clamp(0.0, 0.999_999_999);
        let seek_to = SeekTo::Time {
            time: Time::new(whole, frac),
            track_id: Some(self.track_id),
        };

        let seeked = match self.format.seek(SeekMode::Accurate, seek_to) {
            Ok(s) => {
                self.seek_at_eof = false;
                s
            }
            Err(SymphoniaError::SeekError(SeekErrorKind::OutOfRange)) => {
                // Seeking exactly at or past EOF (e.g. VBR duration overestimate) cleanly enters EOF
                // rather than tearing down the session as a fatal error.
                self.decoder.reset();
                self.skip_frames_after_seek = 0;
                self.seek_at_eof = true;
                if let Some(expected) = self
                    .expected_pcm_frames
                    .or(self.expected_flac_min_frames)
                {
                    self.current_pos_frames = expected;
                    self.seek_origin_frames = expected;
                }
                return Ok(clamped);
            }
            Err(e) => return Err(format!("Seek thất bại: {e}")),
        };
        self.decoder.reset();

        if seeked.required_ts > seeked.actual_ts {
            if let Some(tb) = self.time_base {
                self.skip_frames_after_seek = ts_to_exact_frames(
                    seeked.required_ts - seeked.actual_ts,
                    tb,
                    self.info.sample_rate,
                );
            } else {
                self.skip_frames_after_seek = 0;
            }
        } else {
            self.skip_frames_after_seek = 0;
        }

        if let Some(tb) = self.time_base {
            let start_ts = seeked.required_ts.max(seeked.actual_ts);
            let t = tb.calc_time(start_ts);
            let pos_secs = t.seconds as f64 + t.frac;
            self.current_pos_frames = ts_to_exact_frames(start_ts, tb, self.info.sample_rate);
            self.seek_origin_frames = self.current_pos_frames;
            Ok(pos_secs)
        } else {
            self.current_pos_frames =
                (clamped * (self.info.sample_rate as f64)).round().max(0.0) as u64;
            self.seek_origin_frames = self.current_pos_frames;
            Ok(clamped)
        }
    }

    fn next_track_packet(&mut self) -> Result<Option<symphonia::core::formats::Packet>, String> {
        if self.expected_pcm_frames.is_some_and(|end| self.current_pos_frames >= end) {
            return Ok(None);
        }
        loop {
            let packet = match self.format.next_packet() {
                Ok(p) => p,
                Err(SymphoniaError::IoError(ref e))
                    if e.kind() == std::io::ErrorKind::UnexpectedEof =>
                {
                    if let Some(expected) = self
                        .expected_pcm_frames
                        .or(self.expected_flac_min_frames)
                    {
                        if self.current_pos_frames < expected || self.skip_frames_after_seek > 0 {
                            return Err(format!(
                                "File {} bị cắt cụt (từ frame {} đã đọc {} frame, dự kiến {} frame)",
                                self.info.codec, self.seek_origin_frames,
                                self.current_pos_frames.saturating_sub(self.seek_origin_frames),
                                expected.saturating_sub(self.seek_origin_frames)
                            ));
                        }
                    }
                    return Ok(None);
                }
                Err(SymphoniaError::ResetRequired) => {
                    self.decoder.reset();
                    continue;
                }
                Err(e) => return Err(format!("Lỗi đọc gói âm thanh: {e}")),
            };
            if packet.track_id() == self.track_id {
                return Ok(Some(packet));
            }
        }
    }

    /// Decodes the next packet into exact signed integer stereo `i32` samples scaled at
    /// `self.pack_bits` (16-bit in `[-32768, 32767]`, 24-bit in `[-8388608, 8388607]`, 32-bit `i32`).
    /// Never passes lossless integer stereo PCM through floating point!
    /// Returns `Ok(true)` if samples were pushed into `out_interleaved`, `Ok(false)` on EOF.
    pub fn decode_next_i32(&mut self, out_interleaved: &mut Vec<i32>) -> Result<bool, String> {
        out_interleaved.clear();
        if self.seek_at_eof {
            return Ok(false);
        }
        let pack_bits = self.pack_bits;
        let mut frame_scratch: Vec<f64> = Vec::new();
        loop {
            let Some(packet) = self.next_track_packet()? else {
                return Ok(false);
            };
            let buf = match classify_decode_result(self.decoder.decode(&packet), &mut self.decode_errors)? {
                DecodeStep::Ok(b) => b,
                DecodeStep::Skip => continue,
                DecodeStep::Reset => {
                    self.decoder.reset();
                    continue;
                }
            };
            let Some((start_frame, frames)) = pcm_window(
                buf.frames(), &mut self.skip_frames_after_seek,
                self.current_pos_frames, self.expected_pcm_frames,
            ) else {
                continue;
            };
            let ch_count = buf.spec().channels.count();
            if ch_count == 0 {
                continue;
            }
            out_interleaved.reserve((frames - start_frame) * 2);

            if ch_count == 2 {
                // Fast exact lossless stereo path: touch zero values!
                match &buf {
                    AudioBufferRef::S16(b) if pack_bits == 16 => {
                        let l = b.chan(0);
                        let r = b.chan(1);
                        for f in start_frame..frames {
                            out_interleaved.push(l[f] as i32);
                            out_interleaved.push(r[f] as i32);
                        }
                    }
                    AudioBufferRef::S24(b) if pack_bits == 24 => {
                        let l = b.chan(0);
                        let r = b.chan(1);
                        for f in start_frame..frames {
                            out_interleaved.push(l[f].inner());
                            out_interleaved.push(r[f].inner());
                        }
                    }
                    AudioBufferRef::S32(b) => {
                        let l = b.chan(0);
                        let r = b.chan(1);
                        for f in start_frame..frames {
                            out_interleaved.push(scale_s32_to_pack_bits(l[f], pack_bits));
                            out_interleaved.push(scale_s32_to_pack_bits(r[f], pack_bits));
                        }
                    }
                    _ => {
                        for f in start_frame..frames {
                            out_interleaved.push(extract_i32_sample(&buf, 0, f, pack_bits));
                            out_interleaved.push(extract_i32_sample(&buf, 1, f, pack_bits));
                        }
                    }
                }
            } else if ch_count == 1 {
                self.had_non_stereo_frame = true;
                for f in start_frame..frames {
                    let s = extract_i32_sample(&buf, 0, f, pack_bits);
                    out_interleaved.push(s);
                    out_interleaved.push(s);
                }
            } else {
                // >2ch channel-mask-aware stereo downmix (marks non-stereo so D1 clears bit-perfect).
                self.had_non_stereo_frame = true;
                let weights = downmix_matrix_for_channels(buf.spec().channels, ch_count);
                frame_scratch.resize(ch_count, 0.0);
                for f in start_frame..frames {
                    for (ch, slot) in frame_scratch.iter_mut().enumerate() {
                        *slot = extract_f64_sample(&buf, ch, f);
                    }
                    let (dl, dr) = downmix_multichannel_frame_f64(&frame_scratch, &weights);
                    out_interleaved.push(float_to_scaled_i32(dl, pack_bits));
                    out_interleaved.push(float_to_scaled_i32(dr, pack_bits));
                }
            }

            if !out_interleaved.is_empty() {
                let emitted = (out_interleaved.len() / 2) as u64;
                self.current_pos_frames = self.current_pos_frames.saturating_add(emitted);
                return Ok(true);
            }
        }
    }

    /// Decodes the next packet into stereo `f64` vectors normalized by exact `2^(N-1)`
    /// for Direct Hi-Res DSP (D2).
    /// Returns `Ok(true)` if frames were pushed into `out_l`/`out_r`, `Ok(false)` on EOF.
    pub fn decode_next_f64(
        &mut self,
        out_l: &mut Vec<f64>,
        out_r: &mut Vec<f64>,
    ) -> Result<bool, String> {
        out_l.clear();
        out_r.clear();
        if self.seek_at_eof {
            return Ok(false);
        }
        let mut frame_scratch: Vec<f64> = Vec::new();
        loop {
            let Some(packet) = self.next_track_packet()? else {
                return Ok(false);
            };
            let buf = match classify_decode_result(self.decoder.decode(&packet), &mut self.decode_errors)? {
                DecodeStep::Ok(b) => b,
                DecodeStep::Skip => continue,
                DecodeStep::Reset => {
                    self.decoder.reset();
                    continue;
                }
            };
            let Some((start_frame, frames)) = pcm_window(
                buf.frames(), &mut self.skip_frames_after_seek,
                self.current_pos_frames, self.expected_pcm_frames,
            ) else {
                continue;
            };
            let ch_count = buf.spec().channels.count();
            if ch_count == 0 {
                continue;
            }
            let n = frames - start_frame;
            out_l.reserve(n);
            out_r.reserve(n);

            if ch_count == 2 {
                for f in start_frame..frames {
                    out_l.push(extract_f64_sample(&buf, 0, f));
                    out_r.push(extract_f64_sample(&buf, 1, f));
                }
            } else if ch_count == 1 {
                self.had_non_stereo_frame = true;
                for f in start_frame..frames {
                    let s = extract_f64_sample(&buf, 0, f);
                    out_l.push(s);
                    out_r.push(s);
                }
            } else {
                self.had_non_stereo_frame = true;
                let weights = downmix_matrix_for_channels(buf.spec().channels, ch_count);
                frame_scratch.resize(ch_count, 0.0);
                for f in start_frame..frames {
                    for (ch, slot) in frame_scratch.iter_mut().enumerate() {
                        *slot = extract_f64_sample(&buf, ch, f);
                    }
                    let (dl, dr) = downmix_multichannel_frame_f64(&frame_scratch, &weights);
                    out_l.push(dl);
                    out_r.push(dr);
                }
            }

            if !out_l.is_empty() {
                self.current_pos_frames = self.current_pos_frames.saturating_add(out_l.len() as u64);
                return Ok(true);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "pure_audio_player_test_{label}_{}_{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_wav_pcm16_stereo(path: &Path, sample_rate: u32, frames: &[[i16; 2]]) {
        let data_bytes = (frames.len() * 4) as u32;
        let riff_size = 36 + data_bytes;
        let mut f = File::create(path).unwrap();
        f.write_all(b"RIFF").unwrap();
        f.write_all(&riff_size.to_le_bytes()).unwrap();
        f.write_all(b"WAVE").unwrap();
        f.write_all(b"fmt ").unwrap();
        f.write_all(&16u32.to_le_bytes()).unwrap();
        f.write_all(&1u16.to_le_bytes()).unwrap(); // PCM
        f.write_all(&2u16.to_le_bytes()).unwrap(); // stereo
        f.write_all(&sample_rate.to_le_bytes()).unwrap();
        let byte_rate = sample_rate * 4;
        f.write_all(&byte_rate.to_le_bytes()).unwrap();
        f.write_all(&4u16.to_le_bytes()).unwrap(); // block align
        f.write_all(&16u16.to_le_bytes()).unwrap(); // bits
        f.write_all(b"data").unwrap();
        f.write_all(&data_bytes.to_le_bytes()).unwrap();
        for pair in frames {
            f.write_all(&pair[0].to_le_bytes()).unwrap();
            f.write_all(&pair[1].to_le_bytes()).unwrap();
        }
    }

    fn write_wav_pcm24_stereo(path: &Path, sample_rate: u32, frames: &[[i32; 2]]) {
        let data_bytes = (frames.len() * 6) as u32;
        let riff_size = 36 + data_bytes;
        let mut f = File::create(path).unwrap();
        f.write_all(b"RIFF").unwrap();
        f.write_all(&riff_size.to_le_bytes()).unwrap();
        f.write_all(b"WAVE").unwrap();
        f.write_all(b"fmt ").unwrap();
        f.write_all(&16u32.to_le_bytes()).unwrap();
        f.write_all(&1u16.to_le_bytes()).unwrap(); // PCM
        f.write_all(&2u16.to_le_bytes()).unwrap(); // stereo
        f.write_all(&sample_rate.to_le_bytes()).unwrap();
        let byte_rate = sample_rate * 6;
        f.write_all(&byte_rate.to_le_bytes()).unwrap();
        f.write_all(&6u16.to_le_bytes()).unwrap(); // block align
        f.write_all(&24u16.to_le_bytes()).unwrap(); // bits
        f.write_all(b"data").unwrap();
        f.write_all(&data_bytes.to_le_bytes()).unwrap();
        for pair in frames {
            let bl = pair[0].to_le_bytes();
            let br = pair[1].to_le_bytes();
            f.write_all(&bl[0..3]).unwrap();
            f.write_all(&br[0..3]).unwrap();
        }
    }

    #[test]
    fn test_bit_perfect_pcm_packing_16_and_24_bit_exact_zero_lsb() {
        let s16: [i32; 6] = [-32768, -1, 0, 1, 0x1234, 32767];

        // 16 -> Pcm16
        let mut out16 = vec![0u8; s16.len() * 2];
        pack_bit_perfect_pcm(&s16, 16, SampleQuantization::Pcm16, &mut out16).unwrap();
        for (i, &expected) in s16.iter().enumerate() {
            let got = i16::from_le_bytes([out16[i * 2], out16[i * 2 + 1]]) as i32;
            assert_eq!(got, expected, "16->Pcm16 mismatch at index {i}");
        }

        // 16 -> zero-padded Pcm24In32
        let mut out16_in32 = vec![0u8; s16.len() * 4];
        pack_bit_perfect_pcm(&s16, 16, SampleQuantization::Pcm24In32, &mut out16_in32).unwrap();
        for (i, &expected) in s16.iter().enumerate() {
            let raw = i32::from_le_bytes(out16_in32[i * 4..i * 4 + 4].try_into().unwrap());
            assert_eq!(raw & 0xFFFF, 0, "lower 16 bits must be exact zero");
            assert_eq!(raw >> 16, expected, "16->Pcm24In32 mismatch at index {i}");
        }

        let s24: [i32; 6] = [-8_388_608, -123_457, -1, 0, 0x12_3456, 8_388_607];

        // 24 -> Pcm24In32
        let mut out24_in32 = vec![0u8; s24.len() * 4];
        pack_bit_perfect_pcm(&s24, 24, SampleQuantization::Pcm24In32, &mut out24_in32).unwrap();
        for (i, &expected) in s24.iter().enumerate() {
            let raw = i32::from_le_bytes(out24_in32[i * 4..i * 4 + 4].try_into().unwrap());
            assert_eq!(raw & 0xFF, 0, "lower 8 bits must be exact zero");
            assert_eq!(raw >> 8, expected, "24->Pcm24In32 mismatch at index {i}");
        }

        // 24 -> Pcm24Packed
        let mut out24_packed = vec![0u8; s24.len() * 3];
        pack_bit_perfect_pcm(&s24, 24, SampleQuantization::Pcm24Packed, &mut out24_packed).unwrap();
        for (i, &expected) in s24.iter().enumerate() {
            let off = i * 3;
            let raw = ((out24_packed[off] as u32) << 8)
                | ((out24_packed[off + 1] as u32) << 16)
                | ((out24_packed[off + 2] as u32) << 24);
            assert_eq!((raw as i32) >> 8, expected, "24->Pcm24Packed mismatch at index {i}");
        }

        // 24 -> Pcm16 MUST fail (never truncate)
        let mut out_trunc = vec![0u8; s24.len() * 2];
        assert!(
            pack_bit_perfect_pcm(&s24, 24, SampleQuantization::Pcm16, &mut out_trunc).is_err(),
            "24-bit -> Pcm16 must return Err to prevent truncation"
        );

        // 32 -> Pcm24In32/Pcm24Packed/Pcm16 MUST fail
        let s32: [i32; 2] = [i32::MIN, i32::MAX];
        let mut out32 = vec![0u8; 8];
        assert!(pack_bit_perfect_pcm(&s32, 32, SampleQuantization::Pcm24In32, &mut out32).is_err());
        assert!(pack_bit_perfect_pcm(&s32, 32, SampleQuantization::Pcm24Packed, &mut out32).is_err());
        assert!(pack_bit_perfect_pcm(&s32, 32, SampleQuantization::Pcm16, &mut out32).is_err());
        pack_bit_perfect_pcm(&s32, 32, SampleQuantization::Pcm32, &mut out32).unwrap();
        assert_eq!(i32::from_le_bytes(out32[0..4].try_into().unwrap()), i32::MIN);
        assert_eq!(i32::from_le_bytes(out32[4..8].try_into().unwrap()), i32::MAX);
    }

    #[test]
    fn test_wav_16bit_44k_and_24bit_96k_decode_bit_exact() {
        let dir = unique_temp_dir("bitexact");

        // 16-bit / 44.1 kHz WAV
        let wav16_path = dir.join("test_16_44k.wav");
        let frames16: Vec<[i16; 2]> = (0..256)
            .map(|i| {
                let l = match i {
                    0 => i16::MIN,
                    1 => i16::MAX,
                    2 => -1,
                    3 => 0,
                    4 => 1,
                    _ => ((i * 257) % 65536 - 32768) as i16,
                };
                let r = l.wrapping_neg();
                [l, r]
            })
            .collect();
        write_wav_pcm16_stereo(&wav16_path, 44_100, &frames16);

        let mut dec16 = TrackDecoder::open(&wav16_path).unwrap();
        assert_eq!(dec16.info.sample_rate, 44_100);
        assert_eq!(dec16.info.bits_per_sample, 16);
        assert_eq!(dec16.info.codec, "WAV");
        assert!(dec16.info.is_lossless);

        let mut decoded16 = Vec::new();
        let mut chunk = Vec::new();
        while dec16.decode_next_i32(&mut chunk).unwrap() {
            decoded16.extend_from_slice(&chunk);
        }
        assert_eq!(decoded16.len(), frames16.len() * 2);

        let mut packed16_in32 = vec![0u8; decoded16.len() * 4];
        pack_bit_perfect_pcm(
            &decoded16,
            dec16.pack_bits,
            SampleQuantization::Pcm24In32,
            &mut packed16_in32,
        )
        .unwrap();
        for (i, pair) in frames16.iter().enumerate() {
            let gl = i32::from_le_bytes(packed16_in32[i * 8..i * 8 + 4].try_into().unwrap());
            let gr = i32::from_le_bytes(packed16_in32[i * 8 + 4..i * 8 + 8].try_into().unwrap());
            assert_eq!(gl & 0xFFFF, 0);
            assert_eq!(gr & 0xFFFF, 0);
            assert_eq!(gl >> 16, pair[0] as i32);
            assert_eq!(gr >> 16, pair[1] as i32);
        }

        // 24-bit / 96 kHz WAV
        let wav24_path = dir.join("test_24_96k.wav");
        let frames24: Vec<[i32; 2]> = (0..256)
            .map(|i| {
                let l = match i {
                    0 => -8_388_608,
                    1 => 8_388_607,
                    2 => -1,
                    3 => 0,
                    4 => 1,
                    5 => 0x5A_A5_3C,
                    6 => -0x23_45_67,
                    _ => ((i as i64 * 65_537) % 16_777_216 - 8_388_608) as i32,
                };
                let r = if l == -8_388_608 { 8_388_607 } else { -l };
                [l, r]
            })
            .collect();
        write_wav_pcm24_stereo(&wav24_path, 96_000, &frames24);

        let mut dec24 = TrackDecoder::open(&wav24_path).unwrap();
        assert_eq!(dec24.info.sample_rate, 96_000);
        assert_eq!(dec24.info.bits_per_sample, 24);
        assert_eq!(dec24.info.codec, "WAV");
        assert!(dec24.info.is_lossless);

        let mut decoded24 = Vec::new();
        while dec24.decode_next_i32(&mut chunk).unwrap() {
            decoded24.extend_from_slice(&chunk);
        }
        assert_eq!(decoded24.len(), frames24.len() * 2);

        let mut packed24_in32 = vec![0u8; decoded24.len() * 4];
        pack_bit_perfect_pcm(
            &decoded24,
            dec24.pack_bits,
            SampleQuantization::Pcm24In32,
            &mut packed24_in32,
        )
        .unwrap();
        for (i, pair) in frames24.iter().enumerate() {
            let gl = i32::from_le_bytes(packed24_in32[i * 8..i * 8 + 4].try_into().unwrap());
            let gr = i32::from_le_bytes(packed24_in32[i * 8 + 4..i * 8 + 8].try_into().unwrap());
            assert_eq!(gl & 0xFF, 0);
            assert_eq!(gr & 0xFF, 0);
            assert_eq!(gl >> 8, pair[0]);
            assert_eq!(gr >> 8, pair[1]);
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_probe_and_seek_wav_track() {
        let dir = unique_temp_dir("probe_seek");
        let wav_path = dir.join("seek_test.wav");
        let ignore_path = dir.join("readme.txt");
        std::fs::write(&ignore_path, "not audio").unwrap();

        let sr = 48_000u32;
        let total_frames = sr as usize; // 1.0 second
        let frames: Vec<[i16; 2]> = (0..total_frames)
            .map(|i| {
                // Encode exact monotonic pattern so we can verify seek position within a few samples.
                let v = (i / 4) as i16;
                [v, -v]
            })
            .collect();
        write_wav_pcm16_stereo(&wav_path, sr, &frames);

        let info = probe_track(&wav_path).unwrap();
        assert_eq!(info.title, "seek_test");
        assert_eq!(info.codec, "WAV");
        assert_eq!(info.sample_rate, 48_000);
        assert_eq!(info.bits_per_sample, 16);
        assert_eq!(info.channels, 2);
        assert!(info.is_lossless);
        assert!((info.duration_secs - 1.0).abs() < 0.01);

        let scanned = scan_folder_tracks(&dir);
        assert_eq!(scanned.len(), 1);
        assert_eq!(scanned[0].title, "seek_test");

        let mut dec = TrackDecoder::open(&wav_path).unwrap();
        let actual_pos = dec.seek(0.5).unwrap();
        assert!((actual_pos - 0.5).abs() < 0.02);

        let mut chunk = Vec::new();
        assert!(dec.decode_next_i32(&mut chunk).unwrap());
        assert!(chunk.len() >= 2);
        let expected_v: i32 = 24_000 / 4; // 6000 at 0.5s (frame 24000)
        assert!(
            (chunk[0] - expected_v).abs() <= 16,
            "seek to 0.5s landed at sample value {}, expected near {}",
            chunk[0],
            expected_v
        );
        assert_eq!(chunk[1], -chunk[0]);

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn write_wav_pcm16_channels(path: &Path, sample_rate: u32, channels: u16, frames: &[i16]) {
        let num_frames = frames.len() / (channels as usize);
        let block_align = channels * 2;
        let data_bytes = (num_frames * (block_align as usize)) as u32;
        let riff_size = 36 + data_bytes;
        let mut f = File::create(path).unwrap();
        f.write_all(b"RIFF").unwrap();
        f.write_all(&riff_size.to_le_bytes()).unwrap();
        f.write_all(b"WAVE").unwrap();
        f.write_all(b"fmt ").unwrap();
        f.write_all(&16u32.to_le_bytes()).unwrap();
        f.write_all(&1u16.to_le_bytes()).unwrap();
        f.write_all(&channels.to_le_bytes()).unwrap();
        f.write_all(&sample_rate.to_le_bytes()).unwrap();
        let byte_rate = sample_rate * (block_align as u32);
        f.write_all(&byte_rate.to_le_bytes()).unwrap();
        f.write_all(&block_align.to_le_bytes()).unwrap();
        f.write_all(&16u16.to_le_bytes()).unwrap();
        f.write_all(b"data").unwrap();
        f.write_all(&data_bytes.to_le_bytes()).unwrap();
        for &s in frames {
            f.write_all(&s.to_le_bytes()).unwrap();
        }
    }

    #[test]
    fn test_multichannel_4ch_wav_not_bit_perfect_verified() {
        let dir = unique_temp_dir("multich");
        let wav4_path = dir.join("quad_4ch.wav");
        let wav1_path = dir.join("mono_1ch.wav");
        let wav2_path = dir.join("stereo_2ch.wav");

        let frames4 = vec![100i16, -100, 200, -200, 300, -300, 400, -400];
        let frames1 = vec![100i16, 200, 300, 400];
        let frames2 = vec![100i16, -100, 200, -200];

        write_wav_pcm16_channels(&wav4_path, 48_000, 4, &frames4);
        write_wav_pcm16_channels(&wav1_path, 48_000, 1, &frames1);
        write_wav_pcm16_channels(&wav2_path, 48_000, 2, &frames2);

        let info4 = probe_track(&wav4_path).unwrap();
        assert_eq!(info4.channels, 4);
        assert!(info4.is_lossless);
        assert!(!is_track_bit_perfect_eligible(&info4, false, 48_000, 24, 16));

        let info1 = probe_track(&wav1_path).unwrap();
        assert_eq!(info1.channels, 1);
        assert!(!is_track_bit_perfect_eligible(&info1, false, 48_000, 24, 16));

        let info2 = probe_track(&wav2_path).unwrap();
        assert_eq!(info2.channels, 2);
        assert!(is_track_bit_perfect_eligible(&info2, false, 48_000, 24, 16));
        assert!(!is_track_bit_perfect_eligible(&info2, true, 48_000, 24, 16));
        assert!(!is_track_bit_perfect_eligible(&info2, false, 96_000, 24, 16));
        assert!(!is_track_bit_perfect_eligible(&info2, false, 48_000, 16, 24));

        let mut lossy = info2.clone();
        lossy.is_lossless = false;
        assert!(!is_track_bit_perfect_eligible(&lossy, false, 48_000, 24, 16));

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn flac_crc8(data: &[u8]) -> u8 {
        let mut crc = 0u8;
        for &b in data {
            crc ^= b;
            for _ in 0..8 {
                if (crc & 0x80) != 0 {
                    crc = (crc << 1) ^ 0x07;
                } else {
                    crc <<= 1;
                }
            }
        }
        crc
    }

    #[test]
    fn test_decode_error_counter_tracks_corrupt_packet() {
        let mut si = [0u8; 34];
        si[0..2].copy_from_slice(&192u16.to_be_bytes());
        si[2..4].copy_from_slice(&192u16.to_be_bytes());
        let packed: u64 = (48_000u64 << 44) | (1u64 << 41) | (15u64 << 36) | 192u64;
        si[10..18].copy_from_slice(&packed.to_be_bytes());

        let mut params = CodecParameters::new();
        params
            .for_codec(CODEC_TYPE_FLAC)
            .with_extra_data(si.to_vec().into_boxed_slice());
        let mut decoder = get_codecs()
            .make(&params, &DecoderOptions::default())
            .expect("FlacDecoder should initialize from STREAMINFO");

        let mut decode_errors = 0u32;
        let hdr = [0xFF, 0xF8, 0x1A, 0x18, 0x00];
        let mut bad_frame = Vec::from(hdr);
        bad_frame.push(flac_crc8(&hdr));
        // Reserved/invalid subframe type (0b0000_0100) + garbage payload -> forces DecodeError.
        bad_frame.extend_from_slice(&[0x04, 0x00, 0x00, 0x00, 0x00, 0x00, 0xDE, 0xAD]);
        let bad_pkt = symphonia::core::formats::Packet::new_from_slice(0, 0, 192, &bad_frame);

        let step = classify_decode_result(decoder.decode(&bad_pkt), &mut decode_errors).unwrap();
        assert!(matches!(step, DecodeStep::Skip));
        assert_eq!(decode_errors, 1);

        // Also ensure truncated packet UnexpectedEof inside decode() returns Err, NOT clean EOF.
        let eof_step = classify_decode_result::<()>(
            Err(SymphoniaError::IoError(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "truncated packet",
            ))),
            &mut decode_errors,
        );
        assert!(eof_step.is_err());

        // Also verify pack_bit_perfect_pcm rejects truncation and undersized buffers cleanly.
        let mut tiny = [0u8; 2];
        assert!(pack_bit_perfect_pcm(&[0i32; 2], 24, SampleQuantization::Pcm16, &mut tiny).is_err());
        assert!(
            pack_bit_perfect_pcm(&[0i32; 2], 16, SampleQuantization::Pcm16, &mut tiny).is_err()
        );
    }

    #[test]
    fn test_51_per_channel_impulse_downmix() {
        let mask_51 = Channels::FRONT_LEFT
            | Channels::FRONT_RIGHT
            | Channels::FRONT_CENTRE
            | Channels::LFE1
            | Channels::REAR_LEFT
            | Channels::REAR_RIGHT;
        let weights = downmix_matrix_for_channels(mask_51, 6);
        assert_eq!(weights.len(), 6);

        let impulse = |idx: usize| -> (f64, f64) {
            let mut frame = [0.0_f64; 6];
            frame[idx] = 1.0;
            downmix_multichannel_frame_f64(&frame, &weights)
        };

        let (fl_l, fl_r) = impulse(0);
        let (fr_l, fr_r) = impulse(1);
        let (fc_l, fc_r) = impulse(2);
        let (lfe_l, lfe_r) = impulse(3);
        let (bl_l, bl_r) = impulse(4);
        let (br_l, br_r) = impulse(5);

        assert!(fl_l > 0.0 && fl_r == 0.0, "FL must pan hard left");
        assert!(fr_l == 0.0 && fr_r > 0.0, "FR must pan hard right");
        assert!(
            fc_l > 0.0 && (fc_l - fc_r).abs() < 1e-12,
            "FC must be symmetric L==R"
        );
        assert!(
            ((fc_l / fl_l) - std::f64::consts::FRAC_1_SQRT_2).abs() < 1e-6,
            "FC ratio to FL must be ~0.7071"
        );
        assert!(
            lfe_l > 0.0 && (lfe_l - lfe_r).abs() < 1e-12,
            "LFE must be symmetric L==R"
        );
        assert!(
            ((lfe_l / fl_l) - 0.5).abs() < 1e-6,
            "LFE ratio to FL must be ~0.5"
        );
        assert!(bl_l > 0.0 && bl_r == 0.0, "BL must pan left");
        assert!(
            ((bl_l / fl_l) - std::f64::consts::FRAC_1_SQRT_2).abs() < 1e-6,
            "BL ratio to FL must be ~0.7071"
        );
        assert!(br_l == 0.0 && br_r > 0.0, "BR must pan right");
        assert!(
            ((br_r / fr_r) - std::f64::consts::FRAC_1_SQRT_2).abs() < 1e-6,
            "BR ratio to FR must be ~0.7071"
        );
    }

    #[test]
    fn test_missing_channels_ineligible_and_nan_float_and_seek_sanitization() {
        let unknown_ch = TrackInfo {
            path: PathBuf::from("unknown.flac"),
            title: "unknown".to_string(),
            codec: "FLAC".to_string(),
            sample_rate: 48_000,
            bits_per_sample: 24,
            channels: 0,
            duration_secs: 10.0,
            is_lossless: true,
        };
        assert!(!is_track_bit_perfect_eligible(&unknown_ch, false, 48_000, 24, 24));

        // Non-finite F32/F64 samples must sanitize to 0.0.
        let mut f32_buf =
            symphonia::core::audio::AudioBuffer::<f32>::new(4, symphonia::core::audio::SignalSpec::new(48_000, Channels::FRONT_LEFT | Channels::FRONT_RIGHT));
        f32_buf.render_reserved(Some(4));
        f32_buf.chan_mut(0)[0] = f32::NAN;
        f32_buf.chan_mut(0)[1] = f32::INFINITY;
        f32_buf.chan_mut(0)[2] = f32::NEG_INFINITY;
        f32_buf.chan_mut(0)[3] = 0.25;
        let bref = AudioBufferRef::F32(std::borrow::Cow::Owned(f32_buf));
        assert_eq!(extract_f64_sample(&bref, 0, 0), 0.0);
        assert_eq!(extract_f64_sample(&bref, 0, 1), 0.0);
        assert_eq!(extract_f64_sample(&bref, 0, 2), 0.0);
        assert_eq!(extract_f64_sample(&bref, 0, 3), 0.25);

        // sanitize_seek_target handles NaN, +Inf, -Inf, negative cleanly.
        assert_eq!(sanitize_seek_target(f64::NAN, 12.5), 0.0);
        assert_eq!(sanitize_seek_target(f64::NEG_INFINITY, 12.5), 0.0);
        assert_eq!(sanitize_seek_target(f64::INFINITY, 12.5), 12.5);
        assert_eq!(sanitize_seek_target(f64::INFINITY, 0.0), 0.0);
        assert_eq!(sanitize_seek_target(-5.0, 12.5), 0.0);
        assert_eq!(sanitize_seek_target(99.0, 12.5), 12.5);
        assert_eq!(sanitize_seek_target(4.25, 12.5), 4.25);
    }

    #[test]
    fn aiff_pcm_bounds_and_seek() {
        let dir = unique_temp_dir("aiff_bounds");
        let path = dir.join("test.aiff");
        for bits in [16u16, 24] {
            let bytes = 48_000 * usize::from(bits / 8) * 2;
            for tail in [false, true] {
                let mut data = b"FORM".to_vec();
                data.extend_from_slice(&(46 + bytes as u32 + if tail { 12 } else { 0 }).to_be_bytes());
                data.extend_from_slice(b"AIFFCOMM");
                data.extend_from_slice(&18u32.to_be_bytes());
                data.extend_from_slice(&2u16.to_be_bytes());
                data.extend_from_slice(&48_000u32.to_be_bytes());
                data.extend_from_slice(&bits.to_be_bytes());
                data.extend_from_slice(&[0x40, 0x0e, 0xbb, 0x80, 0, 0, 0, 0, 0, 0]);
                data.extend_from_slice(b"SSND");
                data.extend_from_slice(&(bytes as u32 + 8).to_be_bytes());
                data.resize(54 + bytes, 0);
                if tail {
                    data.extend_from_slice(b"NAME");
                    data.extend_from_slice(&4u32.to_be_bytes());
                    data.extend_from_slice(b"Test");
                }
                std::fs::write(&path, &data).unwrap();
                assert_eq!(probe_track(&path).unwrap().duration_secs, 1.0);
                for (pos, expected) in [(0.0, 48_000), (0.25, 36_000), (1.0, 0)] {
                    let mut d = TrackDecoder::open(&path).unwrap();
                    if pos > 0.0 {
                        d.seek(pos).unwrap();
                    }
                    let mut pcm = Vec::new();
                    let mut count = 0;
                    while d.decode_next_i32(&mut pcm).unwrap() {
                        assert!(pcm.iter().all(|&v| v == 0));
                        count += pcm.len() / 2;
                    }
                    assert_eq!(count, expected);
                    d.seek(pos).unwrap();
                    let (mut l, mut r) = (Vec::new(), Vec::new());
                    count = 0;
                    while d.decode_next_f64(&mut l, &mut r).unwrap() {
                        assert!(l.iter().chain(&r).all(|&v| v == 0.0));
                        count += l.len();
                    }
                    assert_eq!(count, expected);
                }
                std::fs::write(&path, &data[..54 + bytes / 2]).unwrap();
                for direct in [true, false] {
                    let mut d = TrackDecoder::open(&path).unwrap();
                    let (mut pcm, mut l, mut r) = (Vec::new(), Vec::new(), Vec::new());
                    loop {
                        let step = if direct {
                            d.decode_next_i32(&mut pcm)
                        } else {
                            d.decode_next_f64(&mut l, &mut r)
                        };
                        match step {
                            Ok(true) => continue,
                            Err(e) if e.contains("cắt cụt") => break,
                            other => panic!("expected truncated AIFF error: {other:?}"),
                        }
                    }
                }
            }
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn test_truncated_wav_pcm_detected_as_error_in_d1_and_d2() {
        let dir = unique_temp_dir("trunc_wav");
        let sr = 48_000u32;
        let declared_frames = 48_000u32;
        let actual_frames = 24_000u32;
        let declared_bytes = declared_frames * 2 * 2;
        let actual_bytes = actual_frames * 2 * 2;

        // Build truncated WAV (header declares 48000 frames, payload contains only 24000).
        let trunc_path = dir.join("truncated.wav");
        let mut trunc_data = Vec::with_capacity(44 + actual_bytes as usize);
        trunc_data.extend_from_slice(b"RIFF");
        trunc_data.extend_from_slice(&(36u32 + declared_bytes).to_le_bytes());
        trunc_data.extend_from_slice(b"WAVEfmt ");
        trunc_data.extend_from_slice(&16u32.to_le_bytes());
        trunc_data.extend_from_slice(&1u16.to_le_bytes()); // PCM
        trunc_data.extend_from_slice(&2u16.to_le_bytes()); // stereo
        trunc_data.extend_from_slice(&sr.to_le_bytes());
        trunc_data.extend_from_slice(&(sr * 4).to_le_bytes());
        trunc_data.extend_from_slice(&4u16.to_le_bytes());
        trunc_data.extend_from_slice(&16u16.to_le_bytes());
        trunc_data.extend_from_slice(b"data");
        trunc_data.extend_from_slice(&declared_bytes.to_le_bytes());
        trunc_data.resize(44 + actual_bytes as usize, 0);
        std::fs::write(&trunc_path, &trunc_data).unwrap();

        // Control WAV with full 48000 frames.
        let full_path = dir.join("full.wav");
        let mut full_data = trunc_data.clone();
        full_data.resize(44 + declared_bytes as usize, 0);
        std::fs::write(&full_path, &full_data).unwrap();

        // D1 path: truncated WAV must error after 24000 frames.
        let mut d1_trunc = TrackDecoder::open(&trunc_path).unwrap();
        let mut buf_i32 = Vec::new();
        let mut d1_frames = 0u64;
        let mut d1_err = None;
        loop {
            match d1_trunc.decode_next_i32(&mut buf_i32) {
                Ok(true) => d1_frames += (buf_i32.len() / 2) as u64,
                Ok(false) => break,
                Err(e) => {
                    d1_err = Some(e);
                    break;
                }
            }
        }
        assert_eq!(d1_frames, actual_frames as u64);
        assert!(
            d1_err.as_deref().is_some_and(|e| e.contains("cắt cụt")),
            "expected truncation error in D1, got {d1_err:?}"
        );

        // D2 path: truncated WAV must error after 24000 frames.
        let mut d2_trunc = TrackDecoder::open(&trunc_path).unwrap();
        let (mut buf_l, mut buf_r) = (Vec::new(), Vec::new());
        let mut d2_frames = 0u64;
        let mut d2_err = None;
        loop {
            match d2_trunc.decode_next_f64(&mut buf_l, &mut buf_r) {
                Ok(true) => d2_frames += buf_l.len() as u64,
                Ok(false) => break,
                Err(e) => {
                    d2_err = Some(e);
                    break;
                }
            }
        }
        assert_eq!(d2_frames, actual_frames as u64);
        assert!(
            d2_err.as_deref().is_some_and(|e| e.contains("cắt cụt")),
            "expected truncation error in D2, got {d2_err:?}"
        );

        // Seek to 0.25s (12000 frames) in truncated WAV must still catch truncation.
        let mut seek_trunc = TrackDecoder::open(&trunc_path).unwrap();
        seek_trunc.seek(0.25).unwrap();
        let mut seek_err = None;
        loop {
            match seek_trunc.decode_next_i32(&mut buf_i32) {
                Ok(true) => {}
                Ok(false) => break,
                Err(e) => {
                    seek_err = Some(e);
                    break;
                }
            }
        }
        assert!(
            seek_err.as_deref().is_some_and(|e| e.contains("cắt cụt")),
            "expected truncation error after seek, got {seek_err:?}"
        );

        seek_trunc.seek(0.75).unwrap();
        let msg = seek_trunc.decode_next_i32(&mut buf_i32).unwrap_err();
        assert!(msg.contains("từ frame 36000 đã đọc 0 frame, dự kiến 12000 frame"), "{msg}");

        // Control: complete WAV finishes cleanly with Ok(false) and full frame count.
        let mut full_dec = TrackDecoder::open(&full_path).unwrap();
        let mut full_frames = 0u64;
        loop {
            match full_dec.decode_next_i32(&mut buf_i32) {
                Ok(true) => full_frames += (buf_i32.len() / 2) as u64,
                Ok(false) => break,
                Err(e) => panic!("unexpected error on full WAV: {e}"),
            }
        }
        assert_eq!(full_frames, declared_frames as u64);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_aiff_pcm_size_overflow() {
        let dir = unique_temp_dir("aiff_edge");

        // 1. Crafted AIFF with u32::MAX frames, u16::MAX channels, u16::MAX bits must error cleanly (no overflow panic/wrap).
        let overflow_path = dir.join("overflow.aiff");
        let mut overflow = Vec::new();
        overflow.extend_from_slice(b"FORM");
        overflow.extend_from_slice(&46u32.to_be_bytes());
        overflow.extend_from_slice(b"AIFF");
        overflow.extend_from_slice(b"COMM");
        overflow.extend_from_slice(&18u32.to_be_bytes());
        overflow.extend_from_slice(&u16::MAX.to_be_bytes()); // channels
        overflow.extend_from_slice(&u32::MAX.to_be_bytes()); // frames
        overflow.extend_from_slice(&u16::MAX.to_be_bytes()); // bits
        overflow.extend_from_slice(&[0u8; 10]); // sample rate float80
        overflow.extend_from_slice(b"SSND");
        overflow.extend_from_slice(&8u32.to_be_bytes());
        overflow.extend_from_slice(&0u32.to_be_bytes()); // offset
        overflow.extend_from_slice(&0u32.to_be_bytes()); // blockSize
        std::fs::write(&overflow_path, &overflow).unwrap();
        let mut f_ov = File::open(&overflow_path).unwrap();
        let err = aiff_layout(&mut f_ov).unwrap_err();
        assert_eq!(
            err.kind(),
            std::io::ErrorKind::InvalidData,
            "expected InvalidData error on huge COMM dimensions, got: {err}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn aiff_swapped_chunks_decode_seek_and_reject_duplicates() {
        let dir = unique_temp_dir("aiff_swapped");
        let path = dir.join("test.aiff");
        let frames = 48_000u32;
        let mut comm = b"COMM".to_vec();
        comm.extend_from_slice(&18u32.to_be_bytes());
        comm.extend_from_slice(&2u16.to_be_bytes());
        comm.extend_from_slice(&frames.to_be_bytes());
        comm.extend_from_slice(&16u16.to_be_bytes());
        comm.extend_from_slice(&[0x40, 0x0e, 0xbb, 0x80, 0, 0, 0, 0, 0, 0]);
        let mut sound = b"SSND".to_vec();
        sound.extend_from_slice(&(8 + frames * 4).to_be_bytes());
        sound.extend_from_slice(&[0; 8]);
        let sample = |i: u32| (i % 32000) as i16;
        for i in 0..frames {
            sound.extend_from_slice(&sample(i).to_be_bytes());
            sound.extend_from_slice(&(-sample(i)).to_be_bytes());
        }
        let odd = b"ANNO\x00\x00\x00\x01x\x00";
        let write = |chunks: &[&[u8]]| {
            let body = chunks.concat();
            let mut data = b"FORM".to_vec();
            data.extend_from_slice(&(4 + body.len() as u32).to_be_bytes());
            data.extend_from_slice(b"AIFF");
            data.extend_from_slice(&body);
            std::fs::write(&path, &data).unwrap();
            data
        };
        let original = write(&[&sound, odd, &comm, odd]);
        assert_eq!(probe_track(&path).unwrap().sample_rate, 48000);
        let mut d = TrackDecoder::open(&path).unwrap();
        let (mut pcm, mut l, mut r) = (Vec::new(), Vec::new(), Vec::new());
        for start in [0, 36000, 12000] {
            if start != 0 {
                d.seek(start as f64 / 48000.0).unwrap();
            }
            let mut i = start;
            while d.decode_next_i32(&mut pcm).unwrap() {
                let (pairs, remainder) = pcm.as_chunks::<2>();
                assert!(remainder.is_empty());
                for &pair in pairs {
                    let v = i32::from(sample(i));
                    assert_eq!(pair, [v, -v]);
                    i += 1;
                }
            }
            assert_eq!(i, frames);
            d.seek(start as f64 / 48000.0).unwrap();
            i = start;
            while d.decode_next_f64(&mut l, &mut r).unwrap() {
                for (&left, &right) in l.iter().zip(&r) {
                    let v = f64::from(sample(i)) / 32768.0;
                    assert_eq!((left, right), (v, -v));
                    i += 1;
                }
            }
            assert_eq!(i, frames);
        }
        drop(d);
        assert_eq!(std::fs::read(&path).unwrap(), original);
        for chunks in [[&sound, &sound, &comm], [&sound, &comm, &sound], [&comm, &sound, &sound]] {
            write(&chunks.map(Vec::as_slice));
            assert!(probe_track(&path).unwrap_err().contains("nhiều khối SSND"));
            assert!(TrackDecoder::open(&path).is_err());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
pub(crate) fn write_synthetic_native_flac(
    path: &Path,
    declared_total_samples: u64,
    actual_blocks: usize,
    leading_id3v2_count: usize,
) {
    use std::io::Write;
    const BLOCK_SIZE: u16 = 1024;
    const SAMPLE_RATE: u32 = 48_000;
    const CHANNELS: u32 = 2;
    const BPS: u32 = 16;

    fn crc8(data: &[u8]) -> u8 {
        let mut crc = 0u8;
        for &b in data {
            crc ^= b;
            for _ in 0..8 {
                crc = if crc & 0x80 != 0 {
                    (crc << 1) ^ 0x07
                } else {
                    crc << 1
                };
            }
        }
        crc
    }

    fn crc16(data: &[u8]) -> u16 {
        let mut crc = 0u16;
        for &b in data {
            crc ^= u16::from(b) << 8;
            for _ in 0..8 {
                crc = if crc & 0x8000 != 0 {
                    (crc << 1) ^ 0x8005
                } else {
                    crc << 1
                };
            }
        }
        crc
    }

    let mut out = Vec::new();
    for _ in 0..leading_id3v2_count {
        // Minimal valid ID3v2.3 tag with 10-byte payload (syncsafe size = 10).
        out.extend_from_slice(b"ID3");
        out.extend_from_slice(&[3, 0, 0, 0, 0, 0, 10]);
        out.extend_from_slice(&[0u8; 10]);
    }
    out.extend_from_slice(b"fLaC");
    // Last metadata block (0x80) | STREAMINFO (0x00), length = 34 bytes.
    out.extend_from_slice(&[0x80, 0x00, 0x00, 34]);
    let mut si = [0u8; 34];
    si[0..2].copy_from_slice(&BLOCK_SIZE.to_be_bytes());
    si[2..4].copy_from_slice(&BLOCK_SIZE.to_be_bytes());
    si[10] = (SAMPLE_RATE >> 12) as u8;
    si[11] = ((SAMPLE_RATE >> 4) & 0xFF) as u8;
    si[12] = (((SAMPLE_RATE & 0x0F) << 4)
        | (((CHANNELS - 1) & 0x07) << 1)
        | (((BPS - 1) >> 4) & 0x01)) as u8;
    si[13] = ((((BPS - 1) & 0x0F) << 4) | (((declared_total_samples >> 32) & 0x0F) as u32)) as u8;
    si[14..18].copy_from_slice(&(declared_total_samples as u32).to_be_bytes());
    out.extend_from_slice(&si);

    assert!(actual_blocks <= 127, "synthetic helper uses 1-byte UTF-8 frame number");
    for idx in 0..actual_blocks {
        let mut frame = Vec::with_capacity(16);
        // Fixed blocksize (0xFFF8), blocksize=1024 (0xA) | sample_rate=48kHz (0xA),
        // stereo independent (0b0001) | 16-bit (0b100) | reserved 0 = 0x18.
        frame.extend_from_slice(&[0xFF, 0xF8, 0xAA, 0x18, idx as u8]);
        let h_crc = crc8(&frame);
        frame.push(h_crc);
        // Constant subframes with distinct non-zero per-block stereo values.
        let val = ((idx as i16) + 1).saturating_mul(100);
        frame.push(0x00); // SUBFRAME_CONSTANT, 0 wasted bits (Left)
        frame.extend_from_slice(&val.to_be_bytes());
        frame.push(0x00); // SUBFRAME_CONSTANT, 0 wasted bits (Right)
        frame.extend_from_slice(&(-val).to_be_bytes());
        let f_crc = crc16(&frame);
        frame.extend_from_slice(&f_crc.to_be_bytes());
        out.extend_from_slice(&frame);
    }

    let mut f = File::create(path).unwrap();
    f.write_all(&out).unwrap();
}

#[test]
fn incomplete_comm_and_missing_pad_are_rejected_before_demux() {
    for (declared, actual) in [(18u32, 17usize), (19, 19)] {
        let mut bytes = b"FORM".to_vec();
        bytes.extend_from_slice(&(12 + declared + (declared & 1)).to_be_bytes());
        bytes.extend_from_slice(b"AIFFCOMM");
        bytes.extend_from_slice(&declared.to_be_bytes());
        bytes.resize(20 + actual, 0);
        let path = std::env::temp_dir().join(format!("comm-{}-{declared}.aiff", std::process::id()));
        std::fs::write(&path, bytes).unwrap();
        let err = probe_track(&path).unwrap_err();
        std::fs::remove_file(path).unwrap();
        assert!(err.contains("COMM") && err.contains("cắt cụt"), "{err}");
    }
}

#[test]
fn native_flac_eof_validates_streaminfo_total_samples_for_d1_and_d2() {
    let dir = std::env::temp_dir().join(format!(
        "pure_audio_flac_eof_{}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();

    let full_path = dir.join("full.flac");
    let cut_path = dir.join("cut.flac");
    let unknown_path = dir.join("unknown.flac");
    let under_path = dir.join("under.flac");
    let id3_3_cut_path = dir.join("id3_3_cut.flac");
    let id3_4_cut_path = dir.join("id3_4_cut.flac");
    let id3_5_cut_path = dir.join("id3_5_cut.flac");

    // 48 blocks × 1024 = 49,152 frames @ 48 kHz (matching review60 geometry).
    write_synthetic_native_flac(&full_path, 49_152, 48, 0);
    write_synthetic_native_flac(&cut_path, 49_152, 24, 0);
    write_synthetic_native_flac(&unknown_path, 0, 48, 0);
    write_synthetic_native_flac(&under_path, 24_576, 48, 0);
    write_synthetic_native_flac(&id3_3_cut_path, 49_152, 24, 3);
    write_synthetic_native_flac(&id3_4_cut_path, 49_152, 24, 4);
    write_synthetic_native_flac(&id3_5_cut_path, 49_152, 24, 5);

    let decode_all = |path: &Path, seek_secs: Option<f64>, d1: bool| -> (u64, Result<(), String>) {
        let mut dec = TrackDecoder::open(path).unwrap();
        if let Some(t) = seek_secs {
            dec.seek(t).unwrap();
        }
        let mut total = 0u64;
        if d1 {
            let mut pcm = Vec::new();
            loop {
                match dec.decode_next_i32(&mut pcm) {
                    Ok(true) => total += (pcm.len() / 2) as u64,
                    Ok(false) => return (total, Ok(())),
                    Err(e) => return (total, Err(e)),
                }
            }
        } else {
            let (mut l, mut r) = (Vec::new(), Vec::new());
            loop {
                match dec.decode_next_f64(&mut l, &mut r) {
                    Ok(true) => total += l.len() as u64,
                    Ok(false) => return (total, Ok(())),
                    Err(e) => return (total, Err(e)),
                }
            }
        }
    };

    for d1 in [true, false] {
        // 1. Complete native FLAC passes at 0 s, 0.25 s, and 0.75 s.
        assert_eq!(decode_all(&full_path, None, d1), (49_152, Ok(())));
        assert_eq!(decode_all(&full_path, Some(0.25), d1), (37_152, Ok(())));
        assert_eq!(decode_all(&full_path, Some(0.75), d1), (13_152, Ok(())));

        // 2. Truncated FLAC at frame boundary returns Err from 0 s and after seek(0.25).
        let (frames0, res0) = decode_all(&cut_path, None, d1);
        assert_eq!(frames0, 24_576);
        let err0 = res0.expect_err("truncated FLAC must not return clean EOF at 0 s");
        assert!(
            err0.contains("FLAC")
                && err0.contains("cắt cụt")
                && err0.contains("từ frame 0 đã đọc 24576 frame, dự kiến 49152 frame"),
            "unexpected error at 0 s (d1={d1}): {err0}"
        );

        let (frames25, res25) = decode_all(&cut_path, Some(0.25), d1);
        assert_eq!(frames25, 12_576);
        let err25 = res25.expect_err("truncated FLAC must not return clean EOF after seek(0.25)");
        assert!(
            err25.contains("FLAC")
                && err25.contains("cắt cụt")
                && err25.contains("từ frame 12000 đã đọc 12576 frame, dự kiến 37152 frame"),
            "unexpected error at 0.25 s (d1={d1}): {err25}"
        );

        // Seeking past physical EOF on truncated FLAC still fails during seek.
        let mut cut_seek = TrackDecoder::open(&cut_path).unwrap();
        assert!(cut_seek.seek(0.75).is_err());

        // 3. Unknown-length native FLAC (total_samples == 0) finishes cleanly.
        assert_eq!(decode_all(&unknown_path, None, d1), (49_152, Ok(())));

        // 4. Underestimated STREAMINFO.total_samples never clips real decoded frames.
        assert_eq!(decode_all(&under_path, None, d1), (49_152, Ok(())));

        // 5. Stacked ID3v2 headers: 3 and 4 tags (<= MAX_LEADING_ID3V2_TAGS) still validate EOF,
        //    while 5 tags (> limit) explicitly bypass STREAMINFO EOF validation.
        for (tag_count, path) in [(3usize, &id3_3_cut_path), (4usize, &id3_4_cut_path)] {
            let (id3_frames, id3_res) = decode_all(path, None, d1);
            assert_eq!(id3_frames, 24_576);
            let id3_err = id3_res.expect_err(&format!(
                "{tag_count} stacked ID3v2 tags on truncated FLAC must error (d1={d1})"
            ));
            assert!(id3_err.contains("cắt cụt"), "{id3_err}");

            let (id3_seek_frames, id3_seek_res) = decode_all(path, Some(0.25), d1);
            assert_eq!(id3_seek_frames, 12_576);
            let id3_seek_err = id3_seek_res.expect_err(&format!(
                "{tag_count} stacked ID3v2 tags after seek(0.25) must error (d1={d1})"
            ));
            assert!(id3_seek_err.contains("cắt cụt"), "{id3_seek_err}");
        }
        assert_eq!(decode_all(&id3_5_cut_path, None, d1), (24_576, Ok(())));
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn excessive_sample_rate_is_rejected_before_ring_allocation() {
    let path = std::env::temp_dir().join(format!("huge_sr_{}.wav", std::process::id()));
    let mut wav = Vec::new();
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&40u32.to_le_bytes());
    wav.extend_from_slice(b"WAVE");
    wav.extend_from_slice(b"fmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
    wav.extend_from_slice(&2u16.to_le_bytes()); // stereo
    wav.extend_from_slice(&10_000_000u32.to_le_bytes()); // absurd 10 MHz rate
    wav.extend_from_slice(&40_000_000u32.to_le_bytes()); // byte rate
    wav.extend_from_slice(&4u16.to_le_bytes()); // block align
    wav.extend_from_slice(&16u16.to_le_bytes()); // bits
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&4u32.to_le_bytes());
    wav.extend_from_slice(&[0u8; 4]);
    std::fs::write(&path, wav).unwrap();

    let err_probe = probe_track(&path).unwrap_err();
    let err_open = TrackDecoder::open(&path).err().unwrap();
    let _ = std::fs::remove_file(&path);

    assert!(err_probe.contains("Sample rate không hợp lệ"), "{err_probe}");
    assert!(err_open.contains("Sample rate không hợp lệ"), "{err_open}");
}
