use std::ffi::c_void;
use windows::core::{GUID, HRESULT, HSTRING, Interface, PCWSTR, PROPVARIANT, PWSTR};
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Foundation::{BOOL, RPC_E_CHANGED_MODE};
use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
use windows::Win32::Media::Audio::{
    eCapture, eConsole, eMultimedia, eRender, EDataFlow, ERole, IMMDevice, IMMDeviceEnumerator,
    MMDeviceEnumerator, DEVICE_STATE_ACTIVE,
};
use windows::Win32::System::Com::StructuredStorage::{PropVariantClear, PropVariantToStringAlloc};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
    COINIT_MULTITHREADED, STGM_READ,
};
use windows::Win32::System::Registry::{
    RegCloseKey, RegEnumValueW, RegOpenKeyExW, HKEY, HKEY_LOCAL_MACHINE, KEY_READ,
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
        self.cable_input_id.is_some() && self.cable_output_id.is_some()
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

fn detect_oem_apo_in_registry(device_id: &str) -> Option<String> {
    // Device ID looks like "{0.0.0.00000000}.{cd2eeec6-266c-4c15-8258-c712c4f58c11}"
    let (_, guid_part) = device_id.split_once("}.{")?;
    let guid = format!("{{{guid_part}");
    let subkey = format!(
        "SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\MMDevices\\Audio\\Render\\{guid}\\Properties"
    );
    let subkey_w = HSTRING::from(subkey);

    unsafe {
        let mut hkey = HKEY::default();
        if RegOpenKeyExW(HKEY_LOCAL_MACHINE, &subkey_w, 0, KEY_READ, &mut hkey).is_err() {
            return None;
        }
        let mut idx = 0u32;
        let mut name_buf = [0u16; 256];
        let mut data_buf = [0u8; 512];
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
            if status.is_err() {
                break;
            }
            if data_len >= 4 {
                let u16_slice = std::slice::from_raw_parts(
                    data_buf.as_ptr() as *const u16,
                    (data_len as usize) / 2,
                );
                let text = String::from_utf16_lossy(u16_slice).to_ascii_lowercase();
                let apo_name = if text.contains("nahimic") || text.contains("a-volute") {
                    Some("Nahimic")
                } else if text.contains("dolby") {
                    Some("Dolby Audio")
                } else if text.contains("dts") {
                    Some("DTS Audio")
                } else if text.contains("maxxaudio") || text.contains("waves") {
                    Some("Waves MaxxAudio")
                } else if text.contains("sonic studio") {
                    Some("Sonic Studio")
                } else if text.contains("bang & olufsen") {
                    Some("Bang & Olufsen")
                } else {
                    None
                };
                if let Some(name) = apo_name {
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

    let cable_input_id = render_devices
        .iter()
        .find(|d| {
            let l = d.name.to_ascii_lowercase();
            l.contains("cable input") || (l.contains("vb-audio") && d.is_virtual_cable)
        })
        .map(|d| d.id.clone());

    let cable_output_id = capture_devices
        .iter()
        .find(|d| {
            let l = d.name.to_ascii_lowercase();
            l.contains("cable output") || (l.contains("vb-audio") && d.is_virtual_cable)
        })
        .map(|d| d.id.clone());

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

pub fn set_default_playback_device(device_id: &str) -> Result<(), String> {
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
        let hr_console = ((*policy.vtbl).set_default_endpoint)(
            raw_ptr,
            PCWSTR(id_h.as_ptr()),
            eConsole,
        );
        let hr_multi = ((*policy.vtbl).set_default_endpoint)(
            raw_ptr,
            PCWSTR(id_h.as_ptr()),
            eMultimedia,
        );
        ((*policy.vtbl).release)(raw_ptr);

        if hr_console.is_err() {
            return Err(format!(
                "SetDefaultEndpoint(eConsole) failed: 0x{:08X}",
                hr_console.0 as u32
            ));
        }
        if hr_multi.is_err() {
            return Err(format!(
                "SetDefaultEndpoint(eMultimedia) failed: 0x{:08X}",
                hr_multi.0 as u32
            ));
        }
    }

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

pub fn set_endpoint_volume(device_id: &str, scalar: f32, mute: bool) -> Result<(), String> {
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
        ep.SetMute(BOOL::from(mute), std::ptr::null())
            .map_err(|e| format!("SetMute failed: {e}"))?;
    }
    Ok(())
}
