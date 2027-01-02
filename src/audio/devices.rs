use serde::{Deserialize, Serialize};
use std::ffi::c_void;
use std::path::PathBuf;
use windows::core::{GUID, HRESULT, HSTRING, Interface, PCWSTR, PROPVARIANT, PWSTR};
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Foundation::{BOOL, ERROR_MORE_DATA, ERROR_NO_MORE_ITEMS, RPC_E_CHANGED_MODE};
use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
use windows::Win32::Media::Audio::{
    eCapture, eCommunications, eConsole, eMultimedia, eRender, EDataFlow, ERole, IMMDevice,
    IMMDeviceEnumerator, MMDeviceEnumerator, DEVICE_STATE_ACTIVE,
};
use windows::Win32::System::Com::StructuredStorage::{PropVariantClear, PropVariantToStringAlloc};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
    COINIT_MULTITHREADED, STGM_READ,
};
use windows::Win32::System::Registry::{
    RegCloseKey, RegEnumValueW, RegOpenKeyExW, HKEY, HKEY_LOCAL_MACHINE, KEY_READ, REG_EXPAND_SZ,
    REG_MULTI_SZ, REG_SZ,
};

#[derive(Debug, Clone)]
pub struct AudioDeviceInfo {
    pub id: String,
    pub name: String,
    pub is_default: bool,
    pub is_virtual_cable: bool,
    pub is_wired_headphone: bool,
    pub detected_apo: Option<String>,
}

#[derive(Debug, Clone)]
pub struct AudioTopology {
    pub render_devices: Vec<AudioDeviceInfo>,
    pub capture_devices: Vec<AudioDeviceInfo>,
    pub default_render_id: Option<String>,
    pub preferred_headphone_id: Option<String>,
    pub cable_input_id: Option<String>,
    pub cable_output_id: Option<String>,
}

impl AudioTopology {
    pub fn has_vb_cable(&self) -> bool {
        self.cable_input_id.is_some()
    }
}

pub struct ComScope {
    should_uninit: bool,
}

impl ComScope {
    pub fn new() -> Result<Self, String> {
        unsafe {
            let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
            if hr == RPC_E_CHANGED_MODE {
                Ok(Self { should_uninit: false })
            } else if hr.is_ok() {
                Ok(Self { should_uninit: true })
            } else {
                Err(format!("CoInitializeEx failed: 0x{:08X}", hr.0 as u32))
            }
        }
    }
}

impl Drop for ComScope {
    fn drop(&mut self) {
        if self.should_uninit {
            unsafe { CoUninitialize() };
        }
    }
}

pub fn create_device_enumerator() -> Result<IMMDeviceEnumerator, String> {
    unsafe {
        CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
            .map_err(|e| format!("Failed to create MMDeviceEnumerator: {e}"))
    }
}

pub fn get_device_id(device: &IMMDevice) -> Result<String, String> {
    unsafe {
        let pwstr: PWSTR = device
            .GetId()
            .map_err(|e| format!("IMMDevice::GetId failed: {e}"))?;
        let s = pwstr.to_string().unwrap_or_default();
        CoTaskMemFree(Some(pwstr.0 as *const c_void));
        Ok(s)
    }
}

pub fn get_device_friendly_name(device: &IMMDevice) -> String {
    unsafe {
        let Ok(store) = device.OpenPropertyStore(STGM_READ) else {
            return String::from("Unknown Audio Device");
        };
        let Ok(mut prop): Result<PROPVARIANT, _> = store.GetValue(&PKEY_Device_FriendlyName) else {
            return String::from("Unknown Audio Device");
        };
        let name = if let Ok(pwstr) = PropVariantToStringAlloc(&prop) {
            let s = pwstr.to_string().unwrap_or_default();
            CoTaskMemFree(Some(pwstr.0 as *const c_void));
            s
        } else {
            String::from("Unknown Audio Device")
        };
        let _ = PropVariantClear(&mut prop);
        name
    }
}

fn decode_utf16le_lossy(bytes: &[u8]) -> String {
    let units = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|b| u16::from_le_bytes([b[0], b[1]]));
    char::decode_utf16(units)
        .map(|r| r.unwrap_or(char::REPLACEMENT_CHARACTER))
        .collect()
}

fn match_apo_name(text: &str) -> Option<&'static str> {
    let lower = text.to_ascii_lowercase();
    if lower.contains("nahimic") || lower.contains("a-volute") {
        Some("Nahimic")
    } else if lower.contains("dolby") {
        Some("Dolby Audio")
    } else if lower.contains("dts") {
        Some("DTS Audio")
    } else if lower.contains("maxxaudio") || lower.contains("waves") {
        Some("Waves MaxxAudio")
    } else if lower.contains("sonic studio") {
        Some("Sonic Studio")
    } else if lower.contains("bang & olufsen") {
        Some("Bang & Olufsen")
    } else {
        None
    }
}

fn scan_registry_subkey_for_apo(subkey: &str) -> Option<String> {
    const MAX_NAME_UNITS: usize = 4096;
    const MAX_DATA_BYTES: usize = 65536;
    const MAX_RETRIES_PER_VALUE: u32 = 4;

    let subkey_w = HSTRING::from(subkey);
    unsafe {
        let mut hkey = HKEY::default();
        if RegOpenKeyExW(HKEY_LOCAL_MACHINE, &subkey_w, 0, KEY_READ, &mut hkey).is_err() {
            return None;
        }
        let mut idx = 0u32;
        let mut retries = 0u32;
        let mut name_buf = vec![0u16; 256];
        let mut data_buf = vec![0u8; 512];
        let mut detected: Option<String> = None;

        loop {
            let mut name_len = name_buf.len() as u32;
            let mut data_len = data_buf.len() as u32;
            let mut val_type = 0u32;
            let status = RegEnumValueW(
                hkey,
                idx,
                PWSTR(name_buf.as_mut_ptr()),
                &mut name_len,
                None,
                Some(&mut val_type),
                Some(data_buf.as_mut_ptr()),
                Some(&mut data_len),
            );
            if status == ERROR_NO_MORE_ITEMS {
                break;
            }
            if status == ERROR_MORE_DATA {
                retries += 1;
                if retries > MAX_RETRIES_PER_VALUE {
                    retries = 0;
                    idx += 1;
                    continue;
                }
                let need_data = data_len as usize;
                let mut grew = false;
                if need_data > data_buf.len() {
                    if need_data > MAX_DATA_BYTES {
                        retries = 0;
                        idx += 1;
                        continue;
                    }
                    data_buf.resize(need_data, 0);
                    grew = true;
                }
                if !grew {
                    if name_buf.len() >= MAX_NAME_UNITS {
                        retries = 0;
                        idx += 1;
                        continue;
                    }
                    let new_len = (name_buf.len() * 2).min(MAX_NAME_UNITS);
                    name_buf.resize(new_len, 0);
                }
                continue;
            }
            retries = 0;
            if status.is_err() {
                idx += 1;
                continue;
            }

            let is_string_type =
                val_type == REG_SZ.0 || val_type == REG_EXPAND_SZ.0 || val_type == REG_MULTI_SZ.0;
            if is_string_type && data_len >= 4 {
                let len = (data_len as usize).min(data_buf.len());
                let text = decode_utf16le_lossy(&data_buf[..len]);
                if let Some(name) = match_apo_name(&text) {
                    detected = Some(name.to_string());
                    break;
                }
            }
            idx += 1;
        }
        let _ = RegCloseKey(hkey);
        detected
    }
}

fn detect_oem_apo_in_registry(device_id: &str) -> Option<String> {
    // Device ID looks like "{0.0.0.00000000}.{cd2eeec6-266c-4c15-8258-c712c4f58c11}"
    let (_, guid_part) = device_id.split_once("}.{")?;
    let guid = format!("{{{guid_part}");
    for leaf in ["Properties", "FxProperties"] {
        let subkey = format!(
            "SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\MMDevices\\Audio\\Render\\{guid}\\{leaf}"
        );
        if let Some(name) = scan_registry_subkey_for_apo(&subkey) {
            return Some(name);
        }
    }
    None
}

fn enumerate_flow(
    enumerator: &IMMDeviceEnumerator,
    flow: EDataFlow,
    default_id: Option<&str>,
) -> Result<Vec<AudioDeviceInfo>, String> {
    unsafe {
        let collection = enumerator
            .EnumAudioEndpoints(flow, DEVICE_STATE_ACTIVE)
            .map_err(|e| format!("EnumAudioEndpoints failed: {e}"))?;
        let count = collection
            .GetCount()
            .map_err(|e| format!("GetCount failed: {e}"))?;

        let mut list = Vec::with_capacity(count as usize);
        for i in 0..count {
            let Ok(device) = collection.Item(i) else {
                continue;
            };
            let Ok(id) = get_device_id(&device) else {
                continue;
            };
            let name = get_device_friendly_name(&device);
            let lower = name.to_ascii_lowercase();
            let is_virtual_cable = lower.contains("vb-audio")
                || lower.contains("cable input")
                || lower.contains("cable output")
                || lower.contains("virtual cable");
            let is_wired_headphone = flow == eRender
                && (lower.contains("headphone") || lower.contains("tai nghe"))
                && !lower.contains("bluetooth")
                && !lower.contains("hands-free")
                && !is_virtual_cable;
            let detected_apo = if flow == eRender {
                detect_oem_apo_in_registry(&id)
            } else {
                None
            };

            list.push(AudioDeviceInfo {
                is_default: default_id == Some(id.as_str()),
                id,
                name,
                is_virtual_cable,
                is_wired_headphone,
                detected_apo,
            });
        }
        Ok(list)
    }
}

fn find_cable_endpoint_id(devices: &[AudioDeviceInfo], preferred: &str) -> Option<String> {
    devices
        .iter()
        .find(|d| {
            let l = d.name.to_ascii_lowercase();
            l.contains(preferred) && !l.contains("16ch")
        })
        .or_else(|| {
            devices
                .iter()
                .find(|d| d.name.to_ascii_lowercase().contains(preferred))
        })
        .or_else(|| {
            devices.iter().find(|d| {
                let l = d.name.to_ascii_lowercase();
                l.contains("vb-audio") && l.contains("16ch")
            })
        })
        .or_else(|| {
            devices
                .iter()
                .find(|d| d.name.to_ascii_lowercase().contains("vb-audio"))
        })
        .map(|d| d.id.clone())
}

pub fn scan_audio_topology() -> Result<AudioTopology, String> {
    let _com = ComScope::new()?;
    let enumerator = create_device_enumerator()?;

    let default_render_id = unsafe {
        enumerator
            .GetDefaultAudioEndpoint(eRender, eConsole)
            .ok()
            .and_then(|d| get_device_id(&d).ok())
    };
    let default_capture_id = unsafe {
        enumerator
            .GetDefaultAudioEndpoint(eCapture, eConsole)
            .ok()
            .and_then(|d| get_device_id(&d).ok())
    };

    let render_devices = enumerate_flow(&enumerator, eRender, default_render_id.as_deref())?;
    let capture_devices = enumerate_flow(&enumerator, eCapture, default_capture_id.as_deref())?;

    // Prefer wired headphone first, then non-virtual default playback device (e.g., USB DAC)
    let preferred_headphone_id = render_devices
        .iter()
        .find(|d| d.is_wired_headphone && d.is_default)
        .or_else(|| render_devices.iter().find(|d| d.is_wired_headphone))
        .or_else(|| {
            render_devices
                .iter()
                .find(|d| d.is_default && !d.is_virtual_cable)
        })
        .map(|d| d.id.clone());

    let cable_input_id = find_cable_endpoint_id(&render_devices, "cable input");
    let cable_output_id = find_cable_endpoint_id(&capture_devices, "cable output");

    Ok(AudioTopology {
        render_devices,
        capture_devices,
        default_render_id,
        preferred_headphone_id,
        cable_input_id,
        cable_output_id,
    })
}

/// Undocumented Windows COM IPolicyConfig interface used by audio switchers (EarTrumpet, SoundSwitch, etc.)
/// to switch the Windows Default Playback Device cleanly without restarting apps.
const CLSID_POLICY_CONFIG_CLIENT: GUID = GUID::from_u128(0x870af99c_171d_4f9e_af0d_e63df40c2bc9);
const IID_IPOLICY_CONFIG: GUID = GUID::from_u128(0xf8679f50_850a_41cf_9c72_430f290290c8);

#[repr(C)]
struct PolicyConfigVtbl {
    query_interface: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    get_mix_format: *const c_void,
    get_device_format: *const c_void,
    reset_device_format: *const c_void,
    set_device_format: *const c_void,
    get_processing_period: *const c_void,
    set_processing_period: *const c_void,
    get_share_mode: *const c_void,
    set_share_mode: *const c_void,
    get_property_value: *const c_void,
    set_property_value: *const c_void,
    set_default_endpoint: unsafe extern "system" fn(*mut c_void, PCWSTR, ERole) -> HRESULT,
    set_endpoint_visibility: unsafe extern "system" fn(*mut c_void, PCWSTR, BOOL) -> HRESULT,
}

#[repr(C)]
struct PolicyConfigRaw {
    vtbl: *const PolicyConfigVtbl,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SavedVolumeEntry {
    pub endpoint_id: String,
    pub before_vol: f32,
    pub before_mute: bool,
    pub applied_vol: Option<f32>,
    pub applied_mute: Option<bool>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum SavedVolumeEntryWire {
    V2 {
        endpoint_id: String,
        before_vol: f32,
        before_mute: bool,
        applied_vol: Option<f32>,
        applied_mute: Option<bool>,
    },
    LegacyTuple(String, f32, bool),
}

impl<'de> Deserialize<'de> for SavedVolumeEntry {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        match SavedVolumeEntryWire::deserialize(deserializer)? {
            SavedVolumeEntryWire::V2 {
                endpoint_id,
                before_vol,
                before_mute,
                applied_vol,
                applied_mute,
            } => Ok(Self {
                endpoint_id,
                before_vol,
                before_mute,
                applied_vol,
                applied_mute,
            }),
            SavedVolumeEntryWire::LegacyTuple(endpoint_id, before_vol, before_mute) => Ok(Self {
                endpoint_id,
                before_vol,
                before_mute,
                applied_vol: if !before_mute { Some(1.0) } else { None },
                applied_mute: None,
            }),
        }
    }
}

pub const RECOVERY_SCHEMA_VERSION: u32 = 2;

fn default_schema_version() -> u32 {
    RECOVERY_SCHEMA_VERSION
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RecoveryState {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    pub console_id: Option<String>,
    pub multimedia_id: Option<String>,
    #[serde(default)]
    pub communications_id: Option<String>,
    pub saved_volumes: Vec<SavedVolumeEntry>,
    pub cable_input_id: String,
}

pub type RenderRolesResult = (
    Result<Option<String>, String>,
    Result<Option<String>, String>,
    Result<Option<String>, String>,
);

#[derive(Debug, Clone, PartialEq)]
pub struct VolumeRestoreOutcome {
    pub restored: bool,
    pub remaining: Option<SavedVolumeEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstanceLockError {
    AlreadyRunning,
    Io(String),
}

pub struct SingleInstanceGuard {
    _file: std::fs::File,
}

fn instance_lock_path() -> Option<PathBuf> {
    std::env::var("APPDATA")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(|d| PathBuf::from(d).join("PureAudio").join("instance.lock"))
}

pub fn acquire_instance_lock_at(
    path: &std::path::Path,
) -> Result<SingleInstanceGuard, InstanceLockError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| {
            InstanceLockError::Io(format!(
                "Failed to create lock dir {}: {e}",
                parent.display()
            ))
        })?;
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true).write(true).create(true).truncate(false);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        opts.share_mode(0);
    }
    let file = opts.open(path).map_err(|e| {
        if matches!(e.raw_os_error(), Some(32) | Some(33)) {
            InstanceLockError::AlreadyRunning
        } else {
            InstanceLockError::Io(format!(
                "Failed to open lock file {}: {e}",
                path.display()
            ))
        }
    })?;
    Ok(SingleInstanceGuard { _file: file })
}

pub fn acquire_instance_lock() -> Result<SingleInstanceGuard, InstanceLockError> {
    let path = instance_lock_path().ok_or_else(|| {
        InstanceLockError::Io("APPDATA is unavailable; cannot acquire instance lock".to_string())
    })?;
    acquire_instance_lock_at(&path)
}

#[derive(Debug, Clone, PartialEq)]
pub struct RecoveryOutcome {
    pub restored_roles: bool,
    pub restored_volumes: usize,
    pub remaining: Option<RecoveryState>,
}

fn recovery_state_path() -> Option<PathBuf> {
    std::env::var("APPDATA")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(|d| PathBuf::from(d).join("PureAudio").join("recovery_state.json"))
}

fn recovery_tmp_path(path: &std::path::Path) -> PathBuf {
    let mut tmp = path.as_os_str().to_os_string();
    tmp.push(".tmp");
    PathBuf::from(tmp)
}

#[cfg(windows)]
fn atomic_replace_file(tmp: &std::path::Path, dst: &std::path::Path) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;
    const MOVEFILE_WRITE_THROUGH: u32 = 0x8;
    #[link(name = "kernel32")]
    extern "system" {
        fn MoveFileExW(
            lp_existing_file_name: *const u16,
            lp_new_file_name: *const u16,
            dw_flags: u32,
        ) -> i32;
    }

    let tmp_w: Vec<u16> = tmp
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let dst_w: Vec<u16> = dst
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let ok = unsafe {
        MoveFileExW(
            tmp_w.as_ptr(),
            dst_w.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if ok == 0 {
        Err(format!(
            "Failed to replace {} with {}: {}",
            dst.display(),
            tmp.display(),
            std::io::Error::last_os_error()
        ))
    } else {
        Ok(())
    }
}

#[cfg(not(windows))]
fn atomic_replace_file(tmp: &std::path::Path, dst: &std::path::Path) -> Result<(), String> {
    std::fs::rename(tmp, dst).map_err(|e| {
        format!(
            "Failed to replace {} with {}: {e}",
            dst.display(),
            tmp.display()
        )
    })
}

fn save_recovery_state_to(path: &std::path::Path, state: &RecoveryState) -> Result<(), String> {
    use std::io::Write;

    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("Failed to create recovery dir {}: {e}", parent.display()))?;
    }
    let json = serde_json::to_string_pretty(state)
        .map_err(|e| format!("Failed to serialize recovery state: {e}"))?;
    let tmp_path = recovery_tmp_path(path);

    let write_res = (|| -> Result<(), String> {
        let mut file = std::fs::File::create(&tmp_path)
            .map_err(|e| format!("Failed to create {}: {e}", tmp_path.display()))?;
        file.write_all(json.as_bytes())
            .map_err(|e| format!("Failed to write {}: {e}", tmp_path.display()))?;
        file.flush()
            .map_err(|e| format!("Failed to flush {}: {e}", tmp_path.display()))?;
        file.sync_all()
            .map_err(|e| format!("Failed to sync {}: {e}", tmp_path.display()))?;
        Ok(())
    })();

    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(e);
    }

    if let Err(e) = atomic_replace_file(&tmp_path, path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(e);
    }
    Ok(())
}

pub fn save_recovery_state(state: &RecoveryState) -> Result<(), String> {
    let path = recovery_state_path()
        .ok_or_else(|| "APPDATA is unavailable; cannot persist recovery state".to_string())?;
    save_recovery_state_to(&path, state)
}

pub fn has_pending_recovery_state_at(path: &std::path::Path) -> bool {
    match std::fs::metadata(path) {
        Ok(_) => true,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(_) => true,
    }
}

pub fn has_pending_recovery_state() -> bool {
    recovery_state_path().is_some_and(|path| has_pending_recovery_state_at(&path))
}

pub fn clear_recovery_state() -> Result<(), String> {
    let Some(path) = recovery_state_path() else {
        return Ok(());
    };
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!(
            "Không thể xóa tệp khôi phục {} ({e})",
            path.display()
        )),
    }
}

/// Restores only the fields (`vol` and/or `mute`) that PureAudio actually applied and that
/// still match what was applied, preserving any concurrent user change.
/// Uses independent scalar and mute setters so a partial failure retains ONLY the failed field.
pub fn restore_volume_entry_with<FV, FSS, FSM>(
    entry: &SavedVolumeEntry,
    get_vol: &FV,
    set_scalar: &mut FSS,
    set_mute: &mut FSM,
) -> VolumeRestoreOutcome
where
    FV: Fn(&str) -> Result<(f32, bool), String>,
    FSS: FnMut(&str, f32) -> Result<(), String>,
    FSM: FnMut(&str, bool) -> Result<(), String>,
{
    if entry.applied_vol.is_none() && entry.applied_mute.is_none() {
        return VolumeRestoreOutcome {
            restored: false,
            remaining: None,
        };
    }
    let Ok((cur_vol, cur_mute)) = get_vol(&entry.endpoint_id) else {
        return VolumeRestoreOutcome {
            restored: false,
            remaining: Some(entry.clone()),
        };
    };

    let restore_vol = entry
        .applied_vol
        .is_some_and(|av| (cur_vol - av).abs() <= 0.005);
    let restore_mute = entry.applied_mute.is_some_and(|am| cur_mute == am);

    let mut restored = false;
    let mut rem_vol = None;
    let mut rem_mute = None;

    if restore_vol {
        if set_scalar(&entry.endpoint_id, entry.before_vol).is_ok() {
            restored = true;
        } else {
            rem_vol = entry.applied_vol;
        }
    }
    if restore_mute {
        if set_mute(&entry.endpoint_id, entry.before_mute).is_ok() {
            restored = true;
        } else {
            rem_mute = entry.applied_mute;
        }
    }

    let remaining = if rem_vol.is_some() || rem_mute.is_some() {
        Some(SavedVolumeEntry {
            endpoint_id: entry.endpoint_id.clone(),
            before_vol: entry.before_vol,
            before_mute: entry.before_mute,
            applied_vol: rem_vol,
            applied_mute: rem_mute,
        })
    } else {
        None
    };

    VolumeRestoreOutcome {
        restored,
        remaining,
    }
}

/// Core recovery logic parameterized over audio getters/setters so it can be unit tested
/// without mutating real Windows audio endpoints.
pub fn recover_state_with<FR, FS, FV, FSS, FSM>(
    state: &RecoveryState,
    get_roles: FR,
    mut set_role: FS,
    get_volume: FV,
    mut set_scalar: FSS,
    mut set_mute: FSM,
) -> RecoveryOutcome
where
    FR: FnOnce() -> RenderRolesResult,
    FS: FnMut(&str, ERole) -> Result<(), String>,
    FV: Fn(&str) -> Result<(f32, bool), String>,
    FSS: FnMut(&str, f32) -> Result<(), String>,
    FSM: FnMut(&str, bool) -> Result<(), String>,
{
    let mut restored_volumes = 0usize;
    let mut remaining_volumes: Vec<SavedVolumeEntry> = Vec::new();

    // Restore endpoint volumes before default roles so Windows never switches back
    // to a physical output while its hardware volume is still raised to 100%.
    for entry in &state.saved_volumes {
        let vol_out = restore_volume_entry_with(entry, &get_volume, &mut set_scalar, &mut set_mute);
        if vol_out.restored {
            restored_volumes += 1;
        }
        if let Some(rem) = vol_out.remaining {
            remaining_volumes.push(rem);
        }
    }

    let (cur_console, cur_multi, cur_comm) = get_roles();
    let mut restored_roles = false;
    let mut remaining_console: Option<String> = None;
    let mut remaining_multimedia: Option<String> = None;
    let mut remaining_communications: Option<String> = None;

    if let Some(ref prev) = state.console_id {
        match cur_console.as_ref() {
            Ok(Some(cur)) if cur == state.cable_input_id.as_str() => {
                if set_role(prev, eConsole).is_ok() {
                    restored_roles = true;
                } else {
                    remaining_console = Some(prev.clone());
                }
            }
            Ok(Some(_)) => {}
            Ok(None) | Err(_) => {
                // Device missing/disconnected or query failed — retain for retry.
                remaining_console = Some(prev.clone());
            }
        }
    }
    if let Some(ref prev) = state.multimedia_id {
        match cur_multi.as_ref() {
            Ok(Some(cur)) if cur == state.cable_input_id.as_str() => {
                if set_role(prev, eMultimedia).is_ok() {
                    restored_roles = true;
                } else {
                    remaining_multimedia = Some(prev.clone());
                }
            }
            Ok(Some(_)) => {}
            Ok(None) | Err(_) => {
                remaining_multimedia = Some(prev.clone());
            }
        }
    }
    if let Some(ref prev) = state.communications_id {
        match cur_comm.as_ref() {
            Ok(Some(cur)) if cur == state.cable_input_id.as_str() => {
                if set_role(prev, eCommunications).is_ok() {
                    restored_roles = true;
                } else {
                    remaining_communications = Some(prev.clone());
                }
            }
            Ok(Some(_)) => {}
            Ok(None) | Err(_) => {
                remaining_communications = Some(prev.clone());
            }
        }
    }

    let remaining = if remaining_console.is_some()
        || remaining_multimedia.is_some()
        || remaining_communications.is_some()
        || !remaining_volumes.is_empty()
    {
        Some(RecoveryState {
            schema_version: RECOVERY_SCHEMA_VERSION,
            console_id: remaining_console,
            multimedia_id: remaining_multimedia,
            communications_id: remaining_communications,
            saved_volumes: remaining_volumes,
            cable_input_id: state.cable_input_id.clone(),
        })
    } else {
        None
    };

    RecoveryOutcome {
        restored_roles,
        restored_volumes,
        remaining,
    }
}

fn recover_from_path_with<FR, FS, FV, FSS, FSM>(
    path: &std::path::Path,
    get_roles: FR,
    set_role: FS,
    get_volume: FV,
    set_scalar: FSS,
    set_mute: FSM,
) -> Option<String>
where
    FR: FnOnce() -> RenderRolesResult,
    FS: FnMut(&str, ERole) -> Result<(), String>,
    FV: Fn(&str) -> Result<(f32, bool), String>,
    FSS: FnMut(&str, f32) -> Result<(), String>,
    FSM: FnMut(&str, bool) -> Result<(), String>,
{
    let raw_bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => {
            return Some(format!(
                "Cảnh báo: không đọc được tệp khôi phục {} ({e}).",
                path.display()
            ));
        }
    };

    let parse_res: Result<RecoveryState, String> = match std::str::from_utf8(&raw_bytes) {
        Ok(text) => serde_json::from_str::<RecoveryState>(text).map_err(|e| e.to_string()),
        Err(e) => Err(e.to_string()),
    };

    let state: RecoveryState = match parse_res {
        Ok(s) => s,
        Err(err_msg) => {
            return Some(match write_unique_corrupt_backup(path, &raw_bytes) {
                Ok(bak_path) => format!(
                    "Cảnh báo: tệp khôi phục {} bị hỏng ({err_msg}); đã sao lưu tới {}. Hãy kiểm tra âm lượng/thiết bị rồi xóa tệp gốc trước khi bật lại.",
                    path.display(),
                    bak_path.display()
                ),
                Err(bak_err) => format!(
                    "Cảnh báo: tệp khôi phục {} bị hỏng ({err_msg}); KHÔNG THỂ sao lưu ({bak_err}).",
                    path.display()
                ),
            });
        }
    };

    let outcome = recover_state_with(&state, get_roles, set_role, get_volume, set_scalar, set_mute);

    let (persist_err, cleanup_err) = if let Some(ref rem) = outcome.remaining {
        (save_recovery_state_to(path, rem).err(), None)
    } else {
        let rm_err = match std::fs::remove_file(path) {
            Ok(()) => None,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => Some(format!("{} ({e})", path.display())),
        };
        (None, rm_err)
    };

    let restored_any = outcome.restored_roles || outcome.restored_volumes > 0;
    match (
        restored_any,
        outcome.remaining.is_some(),
        persist_err,
        cleanup_err,
    ) {
        (_, _, Some(err), _) => Some(format!(
            "Cảnh báo: không lưu được trạng thái khôi phục còn lại ({err})."
        )),
        (true, _, None, Some(err)) => Some(format!(
            "Đã khôi phục thiết bị & âm lượng từ phiên trước, nhưng chưa xóa được tệp khôi phục {err}. Hãy thử lại khi tệp hết bị khóa."
        )),
        (false, _, None, Some(err)) => Some(format!(
            "Không còn mục cần khôi phục, nhưng chưa xóa được tệp khôi phục {err}. Hãy thử lại khi tệp hết bị khóa."
        )),
        (true, true, None, None) => Some(
            "Đã khôi phục một phần thiết bị/âm lượng từ phiên trước; sẽ thử lại phần còn lại ở lần mở sau."
                .to_string(),
        ),
        (true, false, None, None) => Some(
            "Đã tự động khôi phục thiết bị & âm lượng từ phiên trước bị thoát đột ngột.".to_string(),
        ),
        (false, true, None, None) => Some(
            "Chưa khôi phục được hết thiết bị/âm lượng từ phiên trước; sẽ thử lại ở lần mở sau."
                .to_string(),
        ),
        (false, false, None, None) => None,
    }
}

/// Checks if a previous session exited abnormally while leaving Windows pointing at VB-Cable
/// or after bumping endpoint volumes to 100% before switching the default device.
/// Only restores roles/fields that still match what the previous session applied so we never
/// overwrite intentional user changes, and retains failed entries for retry on next startup.
pub fn recover_from_previous_crash() -> Option<String> {
    let path = recovery_state_path()?;
    recover_from_path_with(
        &path,
        get_default_render_roles,
        set_default_playback_device_for_role,
        get_endpoint_volume,
        set_endpoint_volume_scalar,
        set_endpoint_mute,
    )
}

pub(crate) fn write_unique_corrupt_backup(
    path: &std::path::Path,
    bytes: &[u8],
) -> Result<PathBuf, String> {
    use std::io::Write;
    if let (Some(parent), Some(base_name)) = (path.parent(), path.file_name()) {
        let prefix = format!("{}.corrupt-", base_name.to_string_lossy());
        if let Ok(entries) = std::fs::read_dir(parent) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if name.starts_with(&prefix)
                    && name.ends_with(".bak")
                    && std::fs::read(entry.path()).ok().as_deref() == Some(bytes)
                {
                    return Ok(entry.path());
                }
            }
        }
    }

    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let mut last_err = String::new();
    for attempt in 0..16u32 {
        let mut bak_os = path.as_os_str().to_os_string();
        if attempt == 0 {
            bak_os.push(format!(".corrupt-{ts}.bak"));
        } else {
            bak_os.push(format!(".corrupt-{ts}-{attempt}.bak"));
        }
        let bak_path = PathBuf::from(bak_os);
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&bak_path)
        {
            Ok(mut file) => {
                file.write_all(bytes)
                    .and_then(|()| file.flush())
                    .and_then(|()| file.sync_all())
                    .map_err(|e| format!("ghi tệp sao lưu {} thất bại: {e}", bak_path.display()))?;
                return Ok(bak_path);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                last_err = e.to_string();
                continue;
            }
            Err(e) => {
                return Err(format!("mở tệp sao lưu {} thất bại: {e}", bak_path.display()));
            }
        }
    }
    Err(format!(
        "không tạo được tên tệp sao lưu duy nhất ({last_err})"
    ))
}

const E_NOTFOUND_HRESULT: i32 = 0x80070490u32 as i32;

unsafe fn query_default_render_role(
    enumerator: &IMMDeviceEnumerator,
    role: ERole,
) -> Result<Option<String>, String> {
    match enumerator.GetDefaultAudioEndpoint(eRender, role) {
        Ok(dev) => get_device_id(&dev).map(Some),
        Err(e) if e.code().0 == E_NOTFOUND_HRESULT => Ok(None),
        Err(e) => Err(format!("GetDefaultAudioEndpoint failed: {e}")),
    }
}

pub fn get_default_render_roles() -> RenderRolesResult {
    let _com = match ComScope::new() {
        Ok(c) => c,
        Err(e) => return (Err(e.clone()), Err(e.clone()), Err(e)),
    };
    let enumerator = match create_device_enumerator() {
        Ok(en) => en,
        Err(e) => return (Err(e.clone()), Err(e.clone()), Err(e)),
    };
    unsafe {
        let console = query_default_render_role(&enumerator, eConsole);
        let multimedia = query_default_render_role(&enumerator, eMultimedia);
        let communications = query_default_render_role(&enumerator, eCommunications);
        (console, multimedia, communications)
    }
}

pub fn set_default_playback_device_for_role(device_id: &str, role: ERole) -> Result<(), String> {
    let _com = ComScope::new()?;
    let id_h = HSTRING::from(device_id);

    unsafe {
        let unk: windows::core::IUnknown =
            CoCreateInstance(&CLSID_POLICY_CONFIG_CLIENT, None, CLSCTX_ALL)
                .map_err(|e| format!("CoCreateInstance(PolicyConfig) failed: {e}"))?;

        let mut raw_ptr: *mut c_void = std::ptr::null_mut();
        let hr = (Interface::vtable(&unk).QueryInterface)(
            Interface::as_raw(&unk),
            &IID_IPOLICY_CONFIG,
            &mut raw_ptr,
        );
        if hr.is_err() || raw_ptr.is_null() {
            return Err(format!(
                "QueryInterface(IPolicyConfig) failed: 0x{:08X}",
                hr.0 as u32
            ));
        }

        let policy = &*(raw_ptr as *const PolicyConfigRaw);
        let hr_role = ((*policy.vtbl).set_default_endpoint)(raw_ptr, PCWSTR(id_h.as_ptr()), role);
        ((*policy.vtbl).release)(raw_ptr);

        if hr_role.is_err() {
            return Err(format!(
                "SetDefaultEndpoint failed: 0x{:08X}",
                hr_role.0 as u32
            ));
        }
    }

    Ok(())
}

/// Restores saved default render roles and returns any role IDs that failed to restore.
#[allow(dead_code)]
pub fn restore_default_render_roles(
    console_id: Option<&str>,
    multimedia_id: Option<&str>,
) -> (Option<String>, Option<String>) {
    let failed_console = console_id.and_then(|cid| {
        if set_default_playback_device_for_role(cid, eConsole).is_err() {
            Some(cid.to_string())
        } else {
            None
        }
    });
    let failed_multi = multimedia_id.and_then(|mid| {
        if set_default_playback_device_for_role(mid, eMultimedia).is_err() {
            Some(mid.to_string())
        } else {
            None
        }
    });
    (failed_console, failed_multi)
}

pub fn set_default_playback_device(device_id: &str) -> Result<(), String> {
    set_default_playback_device_for_role(device_id, eConsole)?;
    set_default_playback_device_for_role(device_id, eMultimedia)?;
    set_default_playback_device_for_role(device_id, eCommunications)?;
    Ok(())
}

pub fn get_endpoint_volume(device_id: &str) -> Result<(f32, bool), String> {
    let _com = ComScope::new()?;
    let enumerator = create_device_enumerator()?;
    let id_h = HSTRING::from(device_id);

    unsafe {
        let dev = enumerator
            .GetDevice(PCWSTR(id_h.as_ptr()))
            .map_err(|e| format!("GetDevice failed: {e}"))?;
        let ep: IAudioEndpointVolume = dev
            .Activate(CLSCTX_ALL, None)
            .map_err(|e| format!("Activate(IAudioEndpointVolume) failed: {e}"))?;
        let vol = ep
            .GetMasterVolumeLevelScalar()
            .map_err(|e| format!("GetMasterVolumeLevelScalar failed: {e}"))?;
        let mute = ep
            .GetMute()
            .map_err(|e| format!("GetMute failed: {e}"))?
            .as_bool();
        Ok((vol, mute))
    }
}

pub fn set_endpoint_volume_scalar(device_id: &str, scalar: f32) -> Result<(), String> {
    let _com = ComScope::new()?;
    let enumerator = create_device_enumerator()?;
    let id_h = HSTRING::from(device_id);

    unsafe {
        let dev = enumerator
            .GetDevice(PCWSTR(id_h.as_ptr()))
            .map_err(|e| format!("GetDevice failed: {e}"))?;
        let ep: IAudioEndpointVolume = dev
            .Activate(CLSCTX_ALL, None)
            .map_err(|e| format!("Activate(IAudioEndpointVolume) failed: {e}"))?;
        ep.SetMasterVolumeLevelScalar(scalar.clamp(0.0, 1.0), std::ptr::null())
            .map_err(|e| format!("SetMasterVolumeLevelScalar failed: {e}"))?;
    }
    Ok(())
}

pub fn set_endpoint_mute(device_id: &str, mute: bool) -> Result<(), String> {
    let _com = ComScope::new()?;
    let enumerator = create_device_enumerator()?;
    let id_h = HSTRING::from(device_id);

    unsafe {
        let dev = enumerator
            .GetDevice(PCWSTR(id_h.as_ptr()))
            .map_err(|e| format!("GetDevice failed: {e}"))?;
        let ep: IAudioEndpointVolume = dev
            .Activate(CLSCTX_ALL, None)
            .map_err(|e| format!("Activate(IAudioEndpointVolume) failed: {e}"))?;
        ep.SetMute(BOOL::from(mute), std::ptr::null())
            .map_err(|e| format!("SetMute failed: {e}"))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::collections::HashMap;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_test_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "pure_audio_devices_test_{label}_{}_{nanos}",
            std::process::id()
        ))
    }

    fn vol_entry(
        id: &str,
        before_vol: f32,
        before_mute: bool,
        applied_vol: Option<f32>,
        applied_mute: Option<bool>,
    ) -> SavedVolumeEntry {
        SavedVolumeEntry {
            endpoint_id: id.into(),
            before_vol,
            before_mute,
            applied_vol,
            applied_mute,
        }
    }

    fn mk_state(
        console_id: Option<&str>,
        multimedia_id: Option<&str>,
        saved_volumes: Vec<SavedVolumeEntry>,
        cable_input_id: &str,
    ) -> RecoveryState {
        RecoveryState {
            schema_version: RECOVERY_SCHEMA_VERSION,
            console_id: console_id.map(str::to_string),
            multimedia_id: multimedia_id.map(str::to_string),
            communications_id: None,
            saved_volumes,
            cable_input_id: cable_input_id.to_string(),
        }
    }

    #[test]
    fn test_recovery_restores_volume_without_role_switch() {
        let state = mk_state(
            Some("hp-id"),
            Some("hp-id"),
            vec![
                vol_entry("hp-id", 0.45, false, Some(1.0), None),
                vol_entry("cable-in", 0.50, false, Some(1.0), None),
                vol_entry("cable-out", 0.35, true, None, None),
            ],
            "cable-in",
        );

        let cur_vols: HashMap<&str, (f32, bool)> = HashMap::from([
            ("hp-id", (1.0, false)),
            ("cable-in", (0.30, false)),
            ("cable-out", (1.0, false)),
        ]);
        let restored_roles = RefCell::new(Vec::new());
        let scalar_writes = RefCell::new(Vec::new());
        let mute_writes = RefCell::new(Vec::new());

        let outcome = recover_state_with(
            &state,
            || (Ok(Some("hp-id".into())), Ok(Some("hp-id".into())), Ok(None)),
            |id, role| {
                restored_roles.borrow_mut().push((id.to_string(), role));
                Ok(())
            },
            |id| cur_vols.get(id).copied().ok_or_else(|| "missing".into()),
            |id, vol| {
                scalar_writes.borrow_mut().push((id.to_string(), vol));
                Ok(())
            },
            |id, mute| {
                mute_writes.borrow_mut().push((id.to_string(), mute));
                Ok(())
            },
        );

        assert!(!outcome.restored_roles);
        assert_eq!(outcome.restored_volumes, 1);
        assert_eq!(outcome.remaining, None);
        assert!(restored_roles.borrow().is_empty());
        assert_eq!(*scalar_writes.borrow(), vec![("hp-id".to_string(), 0.45)]);
        assert!(mute_writes.borrow().is_empty());
    }

    #[test]
    fn test_recovery_preserves_user_muted_volume_even_when_role_restored() {
        let state = mk_state(
            Some("hp-id"),
            Some("hp-id"),
            vec![vol_entry("hp-id", 0.75, false, Some(1.0), None)],
            "cable",
        );
        let reads = Cell::new(0usize);
        let scalar_writes = RefCell::new(Vec::new());
        let mute_writes = RefCell::new(Vec::new());

        let outcome = recover_state_with(
            &state,
            || (Ok(Some("cable".into())), Ok(Some("cable".into())), Ok(None)),
            |_id, _role| Ok(()),
            |_id| {
                reads.set(reads.get() + 1);
                Ok((0.12, true))
            },
            |id, vol| {
                scalar_writes.borrow_mut().push((id.to_string(), vol));
                Ok(())
            },
            |id, mute| {
                mute_writes.borrow_mut().push((id.to_string(), mute));
                Ok(())
            },
        );

        assert!(outcome.restored_roles);
        assert_eq!(outcome.restored_volumes, 0);
        assert_eq!(outcome.remaining, None);
        assert_eq!(reads.get(), 1);
        assert!(scalar_writes.borrow().is_empty());
        assert!(mute_writes.borrow().is_empty());
    }

    #[test]
    fn test_recovery_restores_volume_but_keeps_new_user_mute() {
        let state = mk_state(
            Some("hp-id"),
            None,
            vec![vol_entry("hp-id", 0.75, false, Some(1.0), None)],
            "cable",
        );
        let scalar_writes = RefCell::new(Vec::new());
        let mute_writes = RefCell::new(Vec::new());

        let outcome = recover_state_with(
            &state,
            || (Ok(Some("cable".into())), Ok(Some("hp-id".into())), Ok(None)),
            |_id, _role| Ok(()),
            |_id| Ok((1.0, true)),
            |id, vol| {
                scalar_writes.borrow_mut().push((id.to_string(), vol));
                Ok(())
            },
            |id, mute| {
                mute_writes.borrow_mut().push((id.to_string(), mute));
                Ok(())
            },
        );

        assert!(outcome.restored_roles);
        assert_eq!(outcome.restored_volumes, 1);
        assert_eq!(outcome.remaining, None);
        assert_eq!(*scalar_writes.borrow(), vec![("hp-id".to_string(), 0.75)]);
        assert!(mute_writes.borrow().is_empty());
    }

    #[test]
    fn test_recovery_retains_role_when_query_fails_or_missing() {
        let state = mk_state(Some("hp-console"), Some("hp-multi"), Vec::new(), "cable-in");

        let outcome_err = recover_state_with(
            &state,
            || (Err("COM failure".into()), Ok(None), Ok(None)),
            |_id, _role| panic!("must not set role when query fails or returns None"),
            |_id| Ok((1.0, false)),
            |_id, _vol| Ok(()),
            |_id, _mute| Ok(()),
        );
        assert!(!outcome_err.restored_roles);
        let rem = outcome_err.remaining.expect("must retain unresolved roles");
        assert_eq!(rem.console_id, Some("hp-console".into()));
        assert_eq!(rem.multimedia_id, Some("hp-multi".into()));

        let outcome_missing = recover_state_with(
            &state,
            || (Ok(None), Ok(Some("other-device".into())), Ok(None)),
            |_id, _role| panic!("must not set role when missing or user-switched"),
            |_id| Ok((1.0, false)),
            |_id, _vol| Ok(()),
            |_id, _mute| Ok(()),
        );
        let rem_missing = outcome_missing.remaining.expect("must retain missing role");
        assert_eq!(rem_missing.console_id, Some("hp-console".into()));
        assert_eq!(rem_missing.multimedia_id, None);
    }

    #[test]
    fn test_recovery_retains_failed_entries_for_retry() {
        let dir = unique_test_dir("retain");
        let path = dir.join("recovery_state.json");

        let fail_entry = vol_entry("hp-fail", 0.25, true, Some(1.0), Some(false));
        let state = mk_state(
            Some("hp-console"),
            Some("hp-multi"),
            vec![
                vol_entry("hp-ok", 0.40, false, Some(1.0), None),
                fail_entry.clone(),
            ],
            "cable-in",
        );

        save_recovery_state_to(&path, &state).expect("initial save");
        let mut updated = state.clone();
        updated
            .saved_volumes
            .push(vol_entry("extra", 0.60, false, Some(1.0), None));
        save_recovery_state_to(&path, &updated).expect("atomic overwrite");
        assert!(!recovery_tmp_path(&path).exists());

        let outcome = recover_state_with(
            &state,
            || (Ok(Some("cable-in".into())), Ok(Some("cable-in".into())), Ok(None)),
            |id, role| {
                if role == eConsole && id == "hp-console" {
                    Ok(())
                } else {
                    Err("device busy".into())
                }
            },
            |_id| Ok((1.0, false)),
            |id, _vol| {
                if id == "hp-ok" {
                    Ok(())
                } else {
                    Err("endpoint unavailable".into())
                }
            },
            |id, _mute| {
                if id == "hp-ok" {
                    Ok(())
                } else {
                    Err("endpoint unavailable".into())
                }
            },
        );

        assert!(outcome.restored_roles);
        assert_eq!(outcome.restored_volumes, 1);
        let rem = outcome.remaining.expect("failed items must be retained");
        assert_eq!(rem.schema_version, RECOVERY_SCHEMA_VERSION);
        assert_eq!(rem.console_id, None);
        assert_eq!(rem.multimedia_id, Some("hp-multi".into()));
        assert_eq!(rem.saved_volumes, vec![fail_entry]);
        assert_eq!(rem.cable_input_id, "cable-in");

        save_recovery_state_to(&path, &rem).expect("save remaining");
        let reloaded: RecoveryState =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(reloaded, rem);
        assert!(!recovery_tmp_path(&path).exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_recovery_clears_when_all_succeed() {
        let dir = unique_test_dir("clear");
        let path = dir.join("recovery_state.json");

        let state = mk_state(
            Some("hp-id"),
            Some("hp-id"),
            vec![
                vol_entry("hp-id", 0.42, false, Some(1.0), None),
                vol_entry("cable-in", 0.70, false, Some(1.0), None),
            ],
            "cable-in",
        );
        save_recovery_state_to(&path, &state).expect("seed recovery file");
        assert!(path.exists());

        let outcome = recover_state_with(
            &state,
            || (Ok(Some("cable-in".into())), Ok(Some("cable-in".into())), Ok(None)),
            |_id, _role| Ok(()),
            |_id| Ok((1.0, false)),
            |_id, _vol| Ok(()),
            |_id, _mute| Ok(()),
        );

        assert!(outcome.restored_roles);
        assert_eq!(outcome.restored_volumes, 2);
        assert_eq!(outcome.remaining, None);

        if let Some(ref rem) = outcome.remaining {
            save_recovery_state_to(&path, rem).unwrap();
        } else {
            std::fs::remove_file(&path).unwrap();
        }
        assert!(!path.exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_partial_setter_failure_retains_only_failed_field() {
        let entry = vol_entry("hp-id", 0.35, true, Some(1.0), Some(false));
        let mut scalar_calls = 0usize;
        let mut mute_calls = 0usize;
        let out = restore_volume_entry_with(
            &entry,
            &|_id| Ok((1.0, false)),
            &mut |_id, _v| {
                scalar_calls += 1;
                Ok(())
            },
            &mut |_id, _m| {
                mute_calls += 1;
                Err("mute write failed".into())
            },
        );
        assert!(out.restored);
        assert_eq!(scalar_calls, 1);
        assert_eq!(mute_calls, 1);
        assert_eq!(
            out.remaining,
            Some(vol_entry("hp-id", 0.35, true, None, Some(false)))
        );

        // Under tightened 0.005 tolerance, 0.99 must NOT match applied_vol = Some(1.0).
        let tol_entry = vol_entry("hp-tol", 0.40, false, Some(1.0), None);
        let tol_out = restore_volume_entry_with(
            &tol_entry,
            &|_id| Ok((0.99, false)),
            &mut |_id, _v| panic!("0.99 must not match 1.0 under 0.005 tolerance"),
            &mut |_id, _m| panic!("mute must not be touched"),
        );
        assert!(!tol_out.restored);
        assert_eq!(tol_out.remaining, None);
    }

    #[test]
    fn test_stop_role_recovery_preserves_user_switched_device() {
        let state = mk_state(Some("hp-old"), Some("hp-old"), Vec::new(), "cable");
        let restored = RefCell::new(Vec::new());

        let outcome = recover_state_with(
            &state,
            || (Ok(Some("usb-dac".into())), Ok(Some("cable".into())), Ok(None)),
            |id, role| {
                restored.borrow_mut().push((id.to_string(), role));
                Ok(())
            },
            |_id| Ok((1.0, false)),
            |_id, _vol| Ok(()),
            |_id, _mute| Ok(()),
        );

        assert!(outcome.restored_roles);
        assert_eq!(outcome.remaining, None);
        assert_eq!(*restored.borrow(), vec![("hp-old".to_string(), eMultimedia)]);
    }

    #[test]
    fn test_legacy_3tuple_recovery_json_migrates_cleanly() {
        let legacy_json = r#"{
            "console_id": "hp-1",
            "multimedia_id": "hp-1",
            "saved_volumes": [
                ["hp-1", 0.45, false],
                ["hp-muted", 0.30, true]
            ],
            "cable_input_id": "cable-in"
        }"#;
        let parsed: RecoveryState = serde_json::from_str(legacy_json).expect("legacy parse");
        assert_eq!(parsed.schema_version, RECOVERY_SCHEMA_VERSION);
        assert_eq!(
            parsed.saved_volumes,
            vec![
                vol_entry("hp-1", 0.45, false, Some(1.0), None),
                vol_entry("hp-muted", 0.30, true, None, None),
            ]
        );
    }

    #[test]
    fn test_corrupt_recovery_json_reports_error_with_path() {
        let dir = unique_test_dir("corrupt");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("recovery_state.json");
        std::fs::write(&path, "{ not valid json").unwrap();

        // Even if a legacy .corrupt.bak directory exists, backup must go to a unique file.
        let legacy_bak_dir = PathBuf::from(format!("{}.corrupt.bak", path.display()));
        std::fs::create_dir_all(&legacy_bak_dir).unwrap();

        let msg = recover_from_path_with(
            &path,
            || (Ok(None), Ok(None), Ok(None)),
            |_id, _role| Ok(()),
            |_id| Ok((1.0, false)),
            |_id, _vol| Ok(()),
            |_id, _mute| Ok(()),
        )
        .expect("corrupt recovery file must return warning message");

        assert!(
            msg.contains(&path.display().to_string()) && msg.contains("đã sao lưu tới"),
            "message must include path and backup path: {msg}"
        );
        let bak_files: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                name.starts_with("recovery_state.json.corrupt-") && name.ends_with(".bak")
            })
            .collect();
        assert_eq!(bak_files.len(), 1, "expected exactly 1 timestamped backup");
        assert_eq!(
            std::fs::read(bak_files[0].path()).unwrap(),
            b"{ not valid json"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_corrupt_recovery_invalid_utf8_and_backup_error() {
        let dir = unique_test_dir("corrupt_utf8");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("recovery_state.json");
        let raw = vec![0xFF, 0xFE, 0x00, 0x80, b'b', b'a', b'd'];
        std::fs::write(&path, &raw).unwrap();

        let msg = recover_from_path_with(
            &path,
            || (Ok(None), Ok(None), Ok(None)),
            |_id, _role| Ok(()),
            |_id| Ok((1.0, false)),
            |_id, _vol| Ok(()),
            |_id, _mute| Ok(()),
        )
        .expect("invalid utf-8 recovery file must return warning");

        assert!(
            msg.contains("đã sao lưu tới"),
            "invalid utf-8 must be backed up verbatim: {msg}"
        );
        let bak_files: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                name.starts_with("recovery_state.json.corrupt-") && name.ends_with(".bak")
            })
            .collect();
        assert_eq!(bak_files.len(), 1);
        assert_eq!(std::fs::read(bak_files[0].path()).unwrap(), raw);

        // Unwritable / missing parent directory must return Err (never claim success).
        let bad_parent = dir.join("not_a_dir");
        std::fs::write(&bad_parent, "x").unwrap();
        assert!(write_unique_corrupt_backup(&bad_parent.join("state.json"), &raw).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_instance_lock_distinguishes_already_running_from_io_error() {
        let dir = unique_test_dir("lock");
        let lock_path = dir.join("instance.lock");

        let guard1 = acquire_instance_lock_at(&lock_path).expect("first lock must succeed");
        assert_eq!(
            acquire_instance_lock_at(&lock_path).err(),
            Some(InstanceLockError::AlreadyRunning)
        );
        drop(guard1);
        let guard2 =
            acquire_instance_lock_at(&lock_path).expect("lock must succeed after first drop");
        drop(guard2);

        // Parent path is an existing regular file -> must return Io(_), not AlreadyRunning.
        let file_as_dir = dir.join("not_a_dir");
        std::fs::write(&file_as_dir, "x").unwrap();
        let bad_lock = file_as_dir.join("instance.lock");
        assert!(matches!(
            acquire_instance_lock_at(&bad_lock),
            Err(InstanceLockError::Io(_))
        ));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn test_recovery_surfaces_remove_file_error_when_locked() {
        use std::os::windows::fs::OpenOptionsExt;

        let dir = unique_test_dir("busy_cleanup");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("recovery_state.json");
        let state = RecoveryState {
            schema_version: RECOVERY_SCHEMA_VERSION,
            console_id: Some("old-hp".to_string()),
            multimedia_id: None,
            communications_id: None,
            saved_volumes: Vec::new(),
            cable_input_id: "cable-in".to_string(),
        };
        save_recovery_state_to(&path, &state).unwrap();

        // Hold FILE_SHARE_READ only so reading succeeds while delete fails on Windows.
        let holder = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(&path)
            .unwrap();

        let msg_locked = recover_from_path_with(
            &path,
            || (Ok(Some("cable-in".to_string())), Ok(None), Ok(None)),
            |_id, _role| Ok(()),
            |_id| Ok((1.0, false)),
            |_id, _vol| Ok(()),
            |_id, _mute| Ok(()),
        )
        .expect("cleanup failure must return warning message");
        assert!(
            msg_locked.contains("chưa xóa được tệp khôi phục")
                && msg_locked.contains(&path.display().to_string()),
            "unexpected warning message: {msg_locked}"
        );
        assert!(path.exists(), "locked recovery file must still exist");

        drop(holder);

        let msg_unlocked = recover_from_path_with(
            &path,
            || (Ok(Some("old-hp".to_string())), Ok(None), Ok(None)),
            |_id, _role| Ok(()),
            |_id| Ok((1.0, false)),
            |_id, _vol| Ok(()),
            |_id, _mute| Ok(()),
        );
        assert_eq!(msg_unlocked, None);
        assert!(!path.exists(), "unlocked recovery file must be deleted");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_corrupt_recovery_deduplicates_identical_backups() {
        let dir = unique_test_dir("corrupt_dedup");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("recovery_state.json");
        let raw = b"{ duplicate bad json";
        std::fs::write(&path, raw).unwrap();

        for _ in 0..3 {
            let msg = recover_from_path_with(
                &path,
                || (Ok(None), Ok(None), Ok(None)),
                |_id, _role| Ok(()),
                |_id| Ok((1.0, false)),
                |_id, _vol| Ok(()),
                |_id, _mute| Ok(()),
            )
            .expect("corrupt file must warn");
            assert!(msg.contains("đã sao lưu tới"), "unexpected msg: {msg}");
        }

        let bak_files: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                name.starts_with("recovery_state.json.corrupt-") && name.ends_with(".bak")
            })
            .collect();
        assert_eq!(bak_files.len(), 1, "identical corrupt backups must dedupe");
        assert_eq!(std::fs::read(bak_files[0].path()).unwrap(), raw);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_decode_utf16le_lossy_unaligned_and_apo_match() {
        let mut raw = vec![0xAAu8]; // force odd alignment offset
        for ch in "Nahimic APO".encode_utf16() {
            raw.extend_from_slice(&ch.to_le_bytes());
        }
        raw.push(0x00); // odd trailing byte must not panic or read UB
        let decoded = decode_utf16le_lossy(&raw[1..]);
        assert_eq!(decoded, "Nahimic APO");
        assert_eq!(match_apo_name(&decoded), Some("Nahimic"));
        assert_eq!(match_apo_name("Realtek Audio"), None);
    }

    #[test]
    fn test_has_pending_recovery_state_at_fail_closed() {
        let dir = unique_test_dir("pending_state");
        std::fs::create_dir_all(&dir).unwrap();
        let missing = dir.join("recovery_state.json");
        assert!(!has_pending_recovery_state_at(&missing));

        std::fs::write(&missing, "{}").unwrap();
        assert!(has_pending_recovery_state_at(&missing));

        // Invalid path containing NUL fails metadata with InvalidInput -> must fail closed (true).
        let bad = std::path::Path::new("bad\0path");
        assert!(has_pending_recovery_state_at(bad));
        let warning = recover_from_path_with(
            bad, || unreachable!(), |_, _| unreachable!(), |_| unreachable!(),
            |_, _| unreachable!(), |_, _| unreachable!(),
        );
        assert!(warning.unwrap().contains("không đọc được"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_find_cable_endpoint_prefers_standard_over_16ch() {
        let mk_dev = |id: &str, name: &str| AudioDeviceInfo {
            id: id.into(),
            name: name.into(),
            is_default: false,
            is_virtual_cable: true,
            is_wired_headphone: false,
            detected_apo: None,
        };

        let render = vec![
            mk_dev("id-16ch", "CABLE In 16ch (VB-Audio Virtual Cable)"),
            mk_dev("id-std", "CABLE Input (VB-Audio Virtual Cable)"),
        ];
        assert_eq!(
            find_cable_endpoint_id(&render, "cable input").as_deref(),
            Some("id-std")
        );

        let only_16ch = vec![mk_dev("id-16ch", "CABLE In 16ch (VB-Audio Virtual Cable)")];
        assert_eq!(
            find_cable_endpoint_id(&only_16ch, "cable input").as_deref(),
            Some("id-16ch")
        );

        let capture = vec![
            mk_dev("id-other", "Voicemeeter Out B1 (VB-Audio Voicemeeter VAIO)"),
            mk_dev("id-out", "CABLE Output (VB-Audio Virtual Cable)"),
        ];
        assert_eq!(
            find_cable_endpoint_id(&capture, "cable output").as_deref(),
            Some("id-out")
        );
    }

    #[test]
    fn test_recovery_restores_volumes_before_roles() {
        let state = mk_state(
            Some("hp-id"),
            Some("hp-id"),
            vec![vol_entry("hp-id", 0.4, false, Some(1.0), None)],
            "cable-in",
        );
        let order = RefCell::new(Vec::<&str>::new());
        let outcome = recover_state_with(
            &state,
            || (Ok(Some("cable-in".into())), Ok(Some("cable-in".into())), Ok(None)),
            |_id, _role| {
                order.borrow_mut().push("role");
                Ok(())
            },
            |_id| Ok((1.0, false)),
            |_id, _vol| {
                order.borrow_mut().push("vol");
                Ok(())
            },
            |_id, _mute| Ok(()),
        );
        assert!(outcome.restored_roles);
        assert_eq!(outcome.restored_volumes, 1);
        assert_eq!(*order.borrow(), vec!["vol", "role", "role"]);
    }

    #[test]
    fn test_recovery_restores_communications_role_and_backward_compat() {
        // Older v2 JSON without communications_id must deserialize cleanly as None.
        let v2_without_comm = r#"{
            "schema_version": 2,
            "console_id": "hp-1",
            "multimedia_id": "hp-1",
            "saved_volumes": [],
            "cable_input_id": "cable-in"
        }"#;
        let parsed: RecoveryState =
            serde_json::from_str(v2_without_comm).expect("v2 without communications_id");
        assert_eq!(parsed.communications_id, None);

        // Restore eCommunications only when still pointing at cable_input_id (after volume restore).
        let state = RecoveryState {
            schema_version: RECOVERY_SCHEMA_VERSION,
            console_id: Some("hp-c".into()),
            multimedia_id: Some("hp-m".into()),
            communications_id: Some("hp-comm".into()),
            saved_volumes: vec![vol_entry("hp-c", 0.5, false, Some(1.0), None)],
            cable_input_id: "cable-in".into(),
        };
        let events = RefCell::new(Vec::new());
        let outcome = recover_state_with(
            &state,
            || {
                (
                    Ok(Some("hp-c".into())),
                    Ok(Some("hp-m".into())),
                    Ok(Some("cable-in".into())),
                )
            },
            |id, role| {
                events.borrow_mut().push((id.to_string(), role));
                Ok(())
            },
            |_id| Ok((1.0, false)),
            |id, _v| {
                events.borrow_mut().push((format!("vol:{id}"), eConsole));
                Ok(())
            },
            |_id, _m| Ok(()),
        );
        assert!(outcome.restored_roles);
        assert_eq!(outcome.restored_volumes, 1);
        assert_eq!(outcome.remaining, None);
        assert_eq!(
            *events.borrow(),
            vec![
                ("vol:hp-c".to_string(), eConsole),
                ("hp-comm".to_string(), eCommunications),
            ]
        );

        // Retain communications_id on setter failure or query error; drop on user switch.
        let comm_only = RecoveryState {
            schema_version: RECOVERY_SCHEMA_VERSION,
            console_id: None,
            multimedia_id: None,
            communications_id: Some("hp-comm".into()),
            saved_volumes: Vec::new(),
            cable_input_id: "cable-in".into(),
        };
        let fail_out = recover_state_with(
            &comm_only,
            || (Ok(None), Ok(None), Ok(Some("cable-in".into()))),
            |_id, _role| Err("busy".into()),
            |_id| Ok((1.0, false)),
            |_id, _v| Ok(()),
            |_id, _m| Ok(()),
        );
        assert_eq!(
            fail_out.remaining.and_then(|r| r.communications_id),
            Some("hp-comm".into())
        );

        let err_out = recover_state_with(
            &comm_only,
            || (Ok(None), Ok(None), Err("COM error".into())),
            |_id, _role| panic!("must not set role on query error"),
            |_id| Ok((1.0, false)),
            |_id, _v| Ok(()),
            |_id, _m| Ok(()),
        );
        assert_eq!(
            err_out.remaining.and_then(|r| r.communications_id),
            Some("hp-comm".into())
        );

        let switched_out = recover_state_with(
            &comm_only,
            || (Ok(None), Ok(None), Ok(Some("user-headset".into()))),
            |_id, _role| panic!("must preserve user-switched communications device"),
            |_id| Ok((1.0, false)),
            |_id, _v| Ok(()),
            |_id, _m| Ok(()),
        );
        assert_eq!(switched_out.remaining, None);
    }
}
