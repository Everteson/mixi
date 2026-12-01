//! Acesso ao áudio do Windows (Core Audio / WASAPI): volume geral e volume por app.
//!
//! Cada chamada cria os objetos COM na hora. É barato (poucos ms) e evita guardar
//! objetos COM entre threads.

// A interface IPolicyConfig abaixo precisa dos nomes do Windows (PascalCase).
#![allow(non_snake_case)]

use std::collections::HashMap;
use std::path::Path;
use std::sync::{LazyLock, Mutex};

use base64::Engine;
use serde::Serialize;
use std::ffi::c_void;

use windows::core::{w, Interface, GUID, HRESULT, HSTRING, PCWSTR, PWSTR};
use windows::Win32::Media::Audio::{AudioSessionStateActive, EDataFlow};
use windows::Win32::System::Registry::{RegGetValueW, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ};
use windows::Win32::System::WinRT::RoGetActivationFactory;
use windows::Win32::Foundation::PROPERTYKEY;
use windows::Win32::Media::Audio::{eCapture, eCommunications, eMultimedia, ERole, DEVICE_STATE_ACTIVE};
use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Foundation::{CloseHandle, S_OK};
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, DeleteDC, DeleteObject, GetDIBits, BITMAPINFO, BITMAPINFOHEADER, BI_RGB,
    DIB_RGB_COLORS,
};
use windows::Win32::Media::Audio::Endpoints::{IAudioEndpointVolume, IAudioMeterInformation};
use windows::Win32::Media::Audio::{
    eConsole, eRender, AudioSessionStateExpired, IAudioSessionControl2, IAudioSessionManager2,
    IMMDevice, IMMDeviceEnumerator, ISimpleAudioVolume, MMDeviceEnumerator,
};
use windows::Win32::Storage::FileSystem::{
    GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CLSCTX_ALL, COINIT_MULTITHREADED, STGM_READ,
};
use windows::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::Shell::SHDefExtractIconW;
use windows::Win32::UI::WindowsAndMessaging::{DestroyIcon, GetIconInfo, HICON, ICONINFO};

// ---------- trocar a saída padrão ----------
// O Windows não tem API pública pra isso. Todo app que faz (EarTrumpet, SoundSwitch…) usa a
// interface interna IPolicyConfig, que existe do Windows 7 ao 11. A ordem dos métodos importa.
#[windows_core::interface("f8679f50-850a-41cf-9c72-430f290290c8")]
unsafe trait IPolicyConfig: windows_core::IUnknown {
    fn GetMixFormat(&self, id: PCWSTR, format: *mut *mut c_void) -> HRESULT;
    fn GetDeviceFormat(&self, id: PCWSTR, default: i32, format: *mut *mut c_void) -> HRESULT;
    fn ResetDeviceFormat(&self, id: PCWSTR) -> HRESULT;
    fn SetDeviceFormat(&self, id: PCWSTR, endpoint: *mut c_void, mix: *mut c_void) -> HRESULT;
    fn GetProcessingPeriod(&self, id: PCWSTR, default: i32, def: *mut i64, min: *mut i64) -> HRESULT;
    fn SetProcessingPeriod(&self, id: PCWSTR, period: *mut i64) -> HRESULT;
    fn GetShareMode(&self, id: PCWSTR, mode: *mut c_void) -> HRESULT;
    fn SetShareMode(&self, id: PCWSTR, mode: *mut c_void) -> HRESULT;
    fn GetPropertyValue(&self, id: PCWSTR, key: *const c_void, value: *mut c_void) -> HRESULT;
    fn SetPropertyValue(&self, id: PCWSTR, key: *const c_void, value: *mut c_void) -> HRESULT;
    fn SetDefaultEndpoint(&self, id: PCWSTR, role: ERole) -> HRESULT;
    fn SetEndpointVisibility(&self, id: PCWSTR, visible: i32) -> HRESULT;
}
const CLSID_POLICY_CONFIG: GUID = GUID::from_u128(0x870af99c_171d_4f9e_af0d_e63df40c2bc9);
/// PKEY_AudioEndpoint_FormFactor: diz se a saída é fone, caixa de som, monitor HDMI…
const PKEY_FORM_FACTOR: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0x1da5d803_d492_4edd_8c23_e0c0ffee7f0e),
    pid: 0,
};

// ---------- saída por app ----------
// Também sem API pública. As Configurações do Windows ("Volume do app e preferências do
// dispositivo") e o EarTrumpet usam a fábrica interna Windows.Media.Internal.AudioPolicyConfig.
// O IID mudou no build 21390 (Windows 11); a ordem dos métodos é a mesma nas duas.
macro_rules! audio_policy_factory {
    ($name:ident, $iid:literal) => {
        #[windows_core::interface($iid)]
        unsafe trait $name: windows_core::IUnknown {
            // IInspectable
            fn GetIids(&self, count: *mut u32, iids: *mut *mut GUID) -> HRESULT;
            fn GetRuntimeClassName(&self, name: *mut *mut c_void) -> HRESULT;
            fn GetTrustLevel(&self, level: *mut i32) -> HRESULT;
            // 19 métodos que não usamos (só ocupam o lugar na tabela)
            fn add_CtxVolumeChange(&self) -> HRESULT;
            fn remove_CtxVolumeChanged(&self) -> HRESULT;
            fn add_RingerVibrateStateChanged(&self) -> HRESULT;
            fn remove_RingerVibrateStateChange(&self) -> HRESULT;
            fn SetVolumeGroupGainForId(&self) -> HRESULT;
            fn GetVolumeGroupGainForId(&self) -> HRESULT;
            fn GetActiveVolumeGroupForEndpointId(&self) -> HRESULT;
            fn GetVolumeGroupsForEndpoint(&self) -> HRESULT;
            fn GetCurrentVolumeContext(&self) -> HRESULT;
            fn SetVolumeGroupMuteForId(&self) -> HRESULT;
            fn GetVolumeGroupMuteForId(&self) -> HRESULT;
            fn SetRingerVibrateState(&self) -> HRESULT;
            fn GetRingerVibrateState(&self) -> HRESULT;
            fn SetPreferredChatApplication(&self) -> HRESULT;
            fn ResetPreferredChatApplication(&self) -> HRESULT;
            fn GetPreferredChatApplication(&self) -> HRESULT;
            fn GetCurrentChatApplications(&self) -> HRESULT;
            fn add_ChatContextChanged(&self) -> HRESULT;
            fn remove_ChatContextChanged(&self) -> HRESULT;
            // os que usamos
            fn SetPersistedDefaultAudioEndpoint(&self, pid: u32, flow: EDataFlow, role: ERole, device: *mut c_void) -> HRESULT;
            fn GetPersistedDefaultAudioEndpoint(&self, pid: u32, flow: EDataFlow, role: ERole, device: *mut *mut c_void) -> HRESULT;
            fn ClearAllPersistedApplicationDefaultEndpoints(&self) -> HRESULT;
        }
    };
}
audio_policy_factory!(IAudioPolicyConfigFactory11, "ab3d4648-e242-459f-b02f-541c70306324");
audio_policy_factory!(IAudioPolicyConfigFactory10, "2a59116d-6c4f-45e0-a74f-707e3fef9258");

enum PolicyFactory {
    Win11(IAudioPolicyConfigFactory11),
    Win10(IAudioPolicyConfigFactory10),
}

impl PolicyFactory {
    fn get() -> R<Self> {
        com_init();
        let class = HSTRING::from("Windows.Media.Internal.AudioPolicyConfig");
        unsafe {
            if windows_build() >= 21390 {
                RoGetActivationFactory::<IAudioPolicyConfigFactory11>(&class).map(Self::Win11).map_err(err)
            } else {
                RoGetActivationFactory::<IAudioPolicyConfigFactory10>(&class).map(Self::Win10).map_err(err)
            }
        }
    }

    unsafe fn set(&self, pid: u32, role: ERole, device: *mut c_void) -> HRESULT {
        match self {
            Self::Win11(f) => f.SetPersistedDefaultAudioEndpoint(pid, eRender, role, device),
            Self::Win10(f) => f.SetPersistedDefaultAudioEndpoint(pid, eRender, role, device),
        }
    }

    unsafe fn get_endpoint(&self, pid: u32, role: ERole, out: *mut *mut c_void) -> HRESULT {
        match self {
            Self::Win11(f) => f.GetPersistedDefaultAudioEndpoint(pid, eRender, role, out),
            Self::Win10(f) => f.GetPersistedDefaultAudioEndpoint(pid, eRender, role, out),
        }
    }
}

/// O número do build do Windows (ex.: 26200), lido do registro.
fn windows_build() -> u32 {
    use std::sync::OnceLock;
    static BUILD: OnceLock<u32> = OnceLock::new();
    *BUILD.get_or_init(|| unsafe {
        let mut buf = [0u16; 32];
        let mut size = (buf.len() * 2) as u32;
        let r = RegGetValueW(
            HKEY_LOCAL_MACHINE,
            w!("SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion"),
            w!("CurrentBuildNumber"),
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr() as _),
            Some(&mut size),
        );
        if r.is_err() {
            return 0;
        }
        let len = (size as usize / 2).saturating_sub(1).min(buf.len());
        String::from_utf16_lossy(&buf[..len]).trim().parse().unwrap_or(0)
    })
}

// A fábrica não usa o id curto da saída ("{0.0.0.00000000}.{guid}"), e sim o caminho do aparelho.
const MMDEVAPI_TOKEN: &str = r"\\?\SWD#MMDEVAPI#";
const DEVINTERFACE_AUDIO_RENDER: &str = "#{e6327cad-dcec-4949-ae8a-991e976a79d2}";

fn pack_device_id(id: &str) -> String {
    format!("{MMDEVAPI_TOKEN}{id}{DEVINTERFACE_AUDIO_RENDER}")
}

fn unpack_device_id(path: &str) -> String {
    path.strip_prefix(MMDEVAPI_TOKEN)
        .unwrap_or(path)
        .strip_suffix(DEVINTERFACE_AUDIO_RENDER)
        .unwrap_or(path)
        .to_string()
}

/// A saída escolhida pra um processo, se ele não segue a padrão.
fn persisted_output(factory: &PolicyFactory, pid: u32) -> Option<String> {
    unsafe {
        let mut raw: *mut c_void = std::ptr::null_mut();
        if factory.get_endpoint(pid, eMultimedia, &mut raw).is_err() || raw.is_null() {
            return None;
        }
        // O Windows entrega um HSTRING nosso: ao virar HSTRING aqui, ele é liberado no fim.
        let hs: HSTRING = std::mem::transmute(raw);
        let id = unpack_device_id(&hs.to_string());
        (!id.is_empty()).then_some(id)
    }
}

/// Manda um app (todas as sessões dele) pra uma saída. `None` volta a seguir a padrão do Windows.
pub fn set_app_output(key: &str, output_id: Option<&str>) -> R<()> {
    let pids: Vec<u32> = {
        let mut p: Vec<u32> = sessions()?.into_iter().filter(|s| s.key == key && s.pid != 0).map(|s| s.pid).collect();
        p.sort_unstable();
        p.dedup();
        p
    };
    if pids.is_empty() {
        return Err("esse app não está usando o som agora".into());
    }
    let factory = PolicyFactory::get()?;
    let packed = output_id.map(|id| HSTRING::from(pack_device_id(id)));
    // HSTRING é um ponteiro só; nulo = "seguir a padrão".
    let raw: *mut c_void = match &packed {
        Some(hs) => unsafe { std::mem::transmute_copy(hs) },
        None => std::ptr::null_mut(),
    };
    for pid in pids {
        for role in [eConsole, eMultimedia] {
            unsafe { factory.set(pid, role, raw) }.ok().map_err(err)?;
        }
    }
    drop(packed);
    ROUTES.lock().unwrap().0 = None; // a próxima leitura busca de novo
    Ok(())
}

// O painel lê o estado a cada 150 ms, mas a lista de saídas e a saída de cada app quase
// nunca mudam: guardamos por 2 s em vez de perguntar ao Windows toda vez.
const ROUTE_TTL: std::time::Duration = std::time::Duration::from_secs(2);
type RouteCache = (Option<std::time::Instant>, Vec<Output>, HashMap<u32, Option<Route>>);
static ROUTES: LazyLock<Mutex<RouteCache>> = LazyLock::new(|| Mutex::new((None, Vec::new(), HashMap::new())));

fn cached_route(pid: u32) -> Option<Route> {
    let mut cache = ROUTES.lock().unwrap();
    if cache.0.is_none_or(|t| t.elapsed() > ROUTE_TTL) {
        *cache = (Some(std::time::Instant::now()), list_outputs().unwrap_or_default(), HashMap::new());
    }
    if let Some(r) = cache.2.get(&pid) {
        return r.clone();
    }
    let route = PolicyFactory::get().ok().and_then(|f| persisted_output(&f, pid)).map(|id| {
        match cache.1.iter().find(|o| o.id == id) {
            Some(o) => Route { id, name: o.name.clone(), kind: o.kind, connected: true },
            None => Route { id, name: "Saída desconectada".into(), kind: "other", connected: false },
        }
    });
    cache.2.insert(pid, route.clone());
    route
}

#[derive(Serialize)]
pub struct Output {
    pub id: String,
    pub name: String,
    pub kind: &'static str,
    pub default: bool,
}

pub const SYSTEM_KEY: &str = "__system";
const ICON_SIZE: i32 = 64;

#[derive(Serialize, Clone)]
pub struct AppInfo {
    pub key: String,
    pub name: String,
    pub icon: Option<String>,
    pub volume: f32,
    pub muted: bool,
    pub peak: f32,
    pub system: bool,
    /// Saída escolhida só pra esse app; None = segue a padrão do Windows.
    pub route: Option<Route>,
    /// id da saída onde ele está tocando de fato (pode ser outra mesmo sem `route`:
    /// alguns apps, como o Discord, escolhem a saída sozinhos).
    pub playing_on: String,
    /// Volume do app em cada saída onde ele tem sessão (como no mixer do Windows).
    pub outputs: Vec<AppOut>,
}

#[derive(Serialize, Clone)]
pub struct AppOut {
    pub device: String,
    pub volume: f32,
    pub muted: bool,
    pub peak: f32,
}

/// Uma saída que tem apps agora, com o volume dela.
#[derive(Serialize)]
pub struct OutState {
    pub id: String,
    pub name: String,
    pub kind: &'static str,
    pub default: bool,
    pub volume: f32,
    pub muted: bool,
    pub peak: f32,
}

#[derive(Serialize, Clone)]
pub struct MicState {
    pub name: String,
    pub volume: f32,
    pub muted: bool,
    pub peak: f32,
}

#[derive(Serialize)]
pub struct MixerState {
    pub mic: Option<MicState>,
    pub device: String,
    pub device_id: String,
    pub device_kind: &'static str,
    pub master: f32,
    pub master_muted: bool,
    pub master_peak: f32,
    pub apps: Vec<AppInfo>,
    /// Saídas com apps (a padrão primeiro), pra agrupar os apps por saída.
    pub outputs: Vec<OutState>,
}

struct Session {
    key: String,
    pid: u32,
    /// id da saída onde essa sessão está tocando
    device: String,
    /// a sessão está tocando agora (não só aberta)
    active: bool,
    exe: Option<String>,
    system: bool,
    volume: ISimpleAudioVolume,
    meter: Option<IAudioMeterInformation>,
}

/// Pra onde um app foi mandado (quando não segue a saída padrão do Windows).
#[derive(Serialize, Clone)]
pub struct Route {
    pub id: String,
    pub name: String,
    pub kind: &'static str,
    /// false: a saída escolhida não está ligada agora (o Windows usa a padrão até ela voltar).
    pub connected: bool,
}

/// Nome bonito e ícone por executável (calcular o ícone custa um pouco, então guardamos).
static EXE_CACHE: LazyLock<Mutex<HashMap<String, (String, Option<String>)>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

type R<T> = Result<T, String>;

fn err(e: windows::core::Error) -> String {
    e.message().to_string()
}

fn com_init() {
    // Pode retornar S_FALSE / RPC_E_CHANGED_MODE se a thread já estiver iniciada; tudo bem.
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
}

fn enumerator() -> R<IMMDeviceEnumerator> {
    com_init();
    unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).map_err(err) }
}

fn default_device() -> R<IMMDevice> {
    unsafe { enumerator()?.GetDefaultAudioEndpoint(eRender, eConsole).map_err(err) }
}

// ---------- microfone ----------

/// O microfone padrão e o de "comunicações" (Discord, Teams…), sem repetir se forem o mesmo.
fn default_mics() -> Vec<IMMDevice> {
    let Ok(en) = enumerator() else { return Vec::new() };
    let mut out: Vec<IMMDevice> = Vec::new();
    let mut ids: Vec<String> = Vec::new();
    for role in [eConsole, eCommunications] {
        let Ok(dev) = (unsafe { en.GetDefaultAudioEndpoint(eCapture, role) }) else { continue };
        let Some(id) = device_id(&dev) else { continue };
        if !ids.contains(&id) {
            ids.push(id);
            out.push(dev);
        }
    }
    out
}

pub fn mic_state() -> Option<MicState> {
    let dev = default_mics().into_iter().next()?;
    unsafe {
        let ep: IAudioEndpointVolume = dev.Activate(CLSCTX_ALL, None).ok()?;
        Some(MicState {
            name: device_name(&dev),
            volume: ep.GetMasterVolumeLevelScalar().unwrap_or(0.0),
            muted: ep.GetMute().map(|b| b.as_bool()).unwrap_or(false),
            peak: dev
                .Activate::<IAudioMeterInformation>(CLSCTX_ALL, None)
                .and_then(|m| m.GetPeakValue())
                .unwrap_or(0.0),
        })
    }
}

pub fn mic_muted() -> bool {
    mic_state().map(|m| m.muted).unwrap_or(false)
}

pub fn set_mic_volume(volume: f32) -> R<()> {
    for dev in default_mics() {
        unsafe {
            let ep: IAudioEndpointVolume = dev.Activate(CLSCTX_ALL, None).map_err(err)?;
            ep.SetMasterVolumeLevelScalar(volume.clamp(0.0, 1.0), std::ptr::null()).map_err(err)?;
        }
    }
    Ok(())
}

/// Muda o mudo dos microfones padrão (os dois papéis, pra valer no Discord também).
pub fn set_mic_mute(muted: bool) -> R<()> {
    for dev in default_mics() {
        unsafe {
            let ep: IAudioEndpointVolume = dev.Activate(CLSCTX_ALL, None).map_err(err)?;
            ep.SetMute(muted, std::ptr::null()).map_err(err)?;
        }
    }
    Ok(())
}

/// Alterna o mudo. Devolve o nome do microfone e se ficou mudo; None se não tem microfone.
pub fn toggle_mic_mute() -> R<Option<(String, bool)>> {
    let Some(mic) = mic_state() else { return Ok(None) };
    let muted = !mic.muted;
    set_mic_mute(muted)?;
    Ok(Some((mic.name, muted)))
}

// ---------- atalhos: app na tela, volume geral, próxima saída ----------

/// A "key" do app que está na frente (a janela com foco), no mesmo formato das sessões.
pub fn foreground_key() -> Option<String> {
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.is_invalid() {
            return None;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == 0 || pid == std::process::id() {
            return None;
        }
        exe_path(pid).map(|p| key_for_exe(&p))
    }
}

fn step(current: f32, delta: f32) -> f32 {
    // anda de 5 em 5% e "gruda" nos múltiplos de 5
    (((current + delta) * 20.0).round() / 20.0).clamp(0.0, 1.0)
}

/// Sobe/desce o volume de um app. None se esse app não tem sessão de áudio.
pub fn nudge_app(key: &str, delta: f32) -> R<Option<(String, f32)>> {
    let list: Vec<Session> = sessions()?.into_iter().filter(|s| s.key == key).collect();
    let Some(first) = list.first() else { return Ok(None) };
    let v = step(unsafe { first.volume.GetMasterVolume() }.unwrap_or(1.0), delta);
    for s in &list {
        unsafe {
            s.volume.SetMasterVolume(v, std::ptr::null()).map_err(err)?;
            if delta > 0.0 {
                let _ = s.volume.SetMute(false, std::ptr::null());
            }
        }
    }
    let name = match &first.exe {
        Some(p) => exe_meta(p).0,
        None => "Sons do sistema".to_string(),
    };
    Ok(Some((name, v)))
}

pub fn nudge_master(delta: f32) -> R<f32> {
    let dev = default_device()?;
    unsafe {
        let ep: IAudioEndpointVolume = dev.Activate(CLSCTX_ALL, None).map_err(err)?;
        let v = step(ep.GetMasterVolumeLevelScalar().map_err(err)?, delta);
        ep.SetMasterVolumeLevelScalar(v, std::ptr::null()).map_err(err)?;
        if delta > 0.0 {
            let _ = ep.SetMute(false, std::ptr::null());
        }
        Ok(v)
    }
}

/// Passa para a próxima saída de áudio da lista. Devolve (nome, tipo).
pub fn next_output() -> R<(String, &'static str)> {
    let list = list_outputs()?;
    if list.len() < 2 {
        return Err("só existe uma saída de áudio".into());
    }
    let i = list.iter().position(|o| o.default).unwrap_or(0);
    let next = &list[(i + 1) % list.len()];
    set_output(&next.id)?;
    Ok((next.name.clone(), next.kind))
}

/// Sessão "leve" pro automático: só o app, o volume e o medidor. Os objetos são COM:
/// use na mesma thread que pediu.
pub struct LiteSession {
    pub key: String,
    pub volume: ISimpleAudioVolume,
    pub meter: Option<IAudioMeterInformation>,
}

pub fn lite_sessions() -> R<Vec<LiteSession>> {
    Ok(sessions()?.into_iter().map(|s| LiteSession { key: s.key, volume: s.volume, meter: s.meter }).collect())
}

/// Pra depurar: cada sessão de áudio, com processo, saída e se está tocando.
pub fn debug_sessions() -> R<Vec<String>> {
    let outputs = list_outputs().unwrap_or_default();
    let name = |id: &str| outputs.iter().find(|o| o.id == id).map(|o| o.name.clone()).unwrap_or_else(|| id.to_string());
    Ok(sessions()?
        .into_iter()
        .map(|s| format!("{:<18} pid {:<6} {:<8} {}", s.key, s.pid, if s.active { "tocando" } else { "parada" }, name(&s.device)))
        .collect())
}

/// O volume geral está no mudo?
pub fn master_muted() -> bool {
    let Ok(dev) = default_device() else { return false };
    unsafe {
        dev.Activate::<IAudioEndpointVolume>(CLSCTX_ALL, None)
            .and_then(|ep| ep.GetMute())
            .map(|b| b.as_bool())
            .unwrap_or(false)
    }
}

/// Alterna o mudo geral. Devolve se ficou mudo.
pub fn toggle_master_mute() -> R<bool> {
    let muted = !master_muted();
    set_master_mute(muted)?;
    Ok(muted)
}

/// Alterna o mudo de um app. Devolve (nome, ficou mudo); None se ele não tem sessão de áudio.
pub fn toggle_app_mute(key: &str) -> R<Option<(String, bool)>> {
    let list: Vec<Session> = sessions()?.into_iter().filter(|s| s.key == key).collect();
    let Some(first) = list.first() else { return Ok(None) };
    let muted = !unsafe { first.volume.GetMute() }.map(|b| b.as_bool()).unwrap_or(false);
    for s in &list {
        unsafe {
            s.volume.SetMute(muted, std::ptr::null()).map_err(err)?;
        }
    }
    let name = match &first.exe {
        Some(p) => exe_meta(p).0,
        None => "Sons do sistema".to_string(),
    };
    Ok(Some((name, muted)))
}

/// Algum app (fora os sons do sistema) está tocando agora?
pub fn any_playing() -> bool {
    let Ok(list) = sessions() else { return false };
    list.iter().any(|s| unsafe {
        !s.system
            && !s.volume.GetMute().map(|b| b.as_bool()).unwrap_or(false)
            && s.meter.as_ref().and_then(|m| m.GetPeakValue().ok()).unwrap_or(0.0) > 0.01
    })
}

fn device_name(dev: &IMMDevice) -> String {
    unsafe {
        dev.OpenPropertyStore(STGM_READ)
            .and_then(|store| store.GetValue(&PKEY_Device_FriendlyName))
            .map(|v| v.to_string())
            .unwrap_or_else(|_| "Saída de áudio".to_string())
    }
}

fn device_id(dev: &IMMDevice) -> Option<String> {
    unsafe {
        let p = dev.GetId().ok()?;
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as _));
        s
    }
}

fn device_kind(dev: &IMMDevice) -> &'static str {
    let factor = unsafe {
        dev.OpenPropertyStore(STGM_READ)
            .and_then(|store| store.GetValue(&PKEY_FORM_FACTOR))
            .ok()
            .and_then(|v| u32::try_from(&v).ok())
    };
    match factor {
        Some(3) | Some(5) => "headphones", // fone / headset
        Some(1) => "speakers",
        Some(7) => "display", // monitor / TV via HDMI ou DisplayPort
        _ => "other",
    }
}

/// Saídas de áudio ativas (fones, caixas, monitor…), marcando a padrão.
pub fn list_outputs() -> R<Vec<Output>> {
    com_init();
    unsafe {
        let en: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).map_err(err)?;
        let default_id = en
            .GetDefaultAudioEndpoint(eRender, eConsole)
            .ok()
            .and_then(|d| device_id(&d));
        let col = en.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE).map_err(err)?;
        let mut out = Vec::new();
        for i in 0..col.GetCount().map_err(err)? {
            let Ok(dev) = col.Item(i) else { continue };
            let Some(id) = device_id(&dev) else { continue };
            out.push(Output {
                default: default_id.as_deref() == Some(id.as_str()),
                name: device_name(&dev),
                kind: device_kind(&dev),
                id,
            });
        }
        out.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
        Ok(out)
    }
}

/// Torna `id` a saída padrão do Windows (para música/jogos e também para chamadas).
pub fn set_output(id: &str) -> R<()> {
    com_init();
    unsafe {
        let pc: IPolicyConfig =
            CoCreateInstance(&CLSID_POLICY_CONFIG, None, CLSCTX_ALL).map_err(err)?;
        let w = wide(id);
        for role in [eConsole, eMultimedia, eCommunications] {
            pc.SetDefaultEndpoint(PCWSTR(w.as_ptr()), role).ok().map_err(err)?;
        }
    }
    Ok(())
}

fn exe_path(pid: u32) -> Option<String> {
    if pid == 0 {
        return None;
    }
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let r = QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len);
        let _ = CloseHandle(h);
        r.ok()?;
        Some(String::from_utf16_lossy(&buf[..len as usize]))
    }
}

fn exe_stem(path: &str) -> String {
    Path::new(path)
        .file_stem()
        .map(|s| s.to_string_lossy().to_lowercase())
        .unwrap_or_default()
}

/// Agrupa pelo nome do executável: as várias abas/processos do Chrome viram um app só.
fn key_for_exe(path: &str) -> String {
    let key = exe_stem(path);
    match key.as_str() {
        "steamwebhelper" => "steam".to_string(),
        _ => key,
    }
}

fn known_name(stem: &str) -> Option<&'static str> {
    Some(match stem {
        "spotify" => "Spotify",
        "discord" | "discordptb" | "discordcanary" => "Discord",
        "chrome" => "Chrome",
        "msedge" => "Edge",
        "firefox" => "Firefox",
        "opera" | "opera_gx" => "Opera",
        "brave" => "Brave",
        "vivaldi" => "Vivaldi",
        "steam" | "steamwebhelper" => "Steam",
        "vlc" => "VLC",
        "ms-teams" | "teams" => "Teams",
        "zoom" => "Zoom",
        "slack" => "Slack",
        "whatsapp" => "WhatsApp",
        "telegram" => "Telegram",
        "obs64" => "OBS",
        "wallpaper32" | "wallpaper64" => "Wallpaper Engine",
        _ => return None,
    })
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Lê o "FileDescription" do executável (ex.: "Google Chrome").
fn file_description(path: &str) -> Option<String> {
    unsafe {
        let w = wide(path);
        let size = GetFileVersionInfoSizeW(PCWSTR(w.as_ptr()), None);
        if size == 0 {
            return None;
        }
        let mut data = vec![0u8; size as usize];
        GetFileVersionInfoW(PCWSTR(w.as_ptr()), None, size, data.as_mut_ptr() as _).ok()?;

        let mut ptr: *mut std::ffi::c_void = std::ptr::null_mut();
        let mut len = 0u32;
        let q = wide("\\VarFileInfo\\Translation");
        if !VerQueryValueW(data.as_ptr() as _, PCWSTR(q.as_ptr()), &mut ptr, &mut len).as_bool() || len < 4 {
            return None;
        }
        let lang = *(ptr as *const u16);
        let cp = *(ptr as *const u16).add(1);
        let q = wide(&format!("\\StringFileInfo\\{lang:04x}{cp:04x}\\FileDescription"));
        if !VerQueryValueW(data.as_ptr() as _, PCWSTR(q.as_ptr()), &mut ptr, &mut len).as_bool() || len == 0 {
            return None;
        }
        let slice = std::slice::from_raw_parts(ptr as *const u16, len as usize);
        let s = String::from_utf16_lossy(slice).trim_end_matches('\0').trim().to_string();
        (!s.is_empty()).then_some(s)
    }
}

fn capitalize(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
        None => String::new(),
    }
}

/// Extrai o ícone do .exe e devolve como data URL PNG.
fn icon_data_url(path: &str) -> Option<String> {
    unsafe {
        let w = wide(path);
        let mut hicon = HICON::default();
        SHDefExtractIconW(PCWSTR(w.as_ptr()), 0, 0, Some(&mut hicon), None, ICON_SIZE as u32)
            .ok()
            .ok()?;
        if hicon.is_invalid() {
            return None;
        }
        let mut info = ICONINFO::default();
        let got = GetIconInfo(hicon, &mut info);
        let mut px = vec![0u8; (ICON_SIZE * ICON_SIZE * 4) as usize];
        let mut lines = 0;
        if got.is_ok() {
            let hdc = CreateCompatibleDC(None);
            let mut bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: ICON_SIZE,
                    biHeight: -ICON_SIZE,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            lines = GetDIBits(
                hdc,
                info.hbmColor,
                0,
                ICON_SIZE as u32,
                Some(px.as_mut_ptr() as _),
                &mut bmi,
                DIB_RGB_COLORS,
            );
            let _ = DeleteDC(hdc);
            let _ = DeleteObject(info.hbmColor.into());
            let _ = DeleteObject(info.hbmMask.into());
        }
        let _ = DestroyIcon(hicon);
        if lines == 0 {
            return None;
        }
        let has_alpha = px.chunks(4).any(|c| c[3] != 0);
        for c in px.chunks_mut(4) {
            c.swap(0, 2); // BGRA -> RGBA
            if !has_alpha {
                c[3] = 255;
            }
        }
        let mut out = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut out, ICON_SIZE as u32, ICON_SIZE as u32);
            enc.set_color(png::ColorType::Rgba);
            enc.set_depth(png::BitDepth::Eight);
            let mut wr = enc.write_header().ok()?;
            wr.write_image_data(&px).ok()?;
        }
        Some(format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(&out)
        ))
    }
}

fn exe_meta(path: &str) -> (String, Option<String>) {
    if let Some(hit) = EXE_CACHE.lock().unwrap().get(path) {
        return hit.clone();
    }
    let stem = exe_stem(path);
    let name = known_name(&stem)
        .map(str::to_string)
        .or_else(|| file_description(path))
        .unwrap_or_else(|| capitalize(&stem));
    let meta = (name, icon_data_url(path));
    EXE_CACHE.lock().unwrap().insert(path.to_string(), meta.clone());
    meta
}

/// As sessões de áudio de uma saída.
fn device_sessions(dev: &IMMDevice, with_system: bool, out: &mut Vec<Session>) -> R<()> {
    let device = device_id(dev).unwrap_or_default();
    unsafe {
        let mgr: IAudioSessionManager2 = dev.Activate(CLSCTX_ALL, None).map_err(err)?;
        let list = mgr.GetSessionEnumerator().map_err(err)?;
        let n = list.GetCount().map_err(err)?;
        for i in 0..n {
            let Ok(ctl) = list.GetSession(i) else { continue };
            let state = ctl.GetState().unwrap_or(AudioSessionStateExpired);
            if state == AudioSessionStateExpired {
                continue;
            }
            let active = state == AudioSessionStateActive;
            let Ok(ctl2) = ctl.cast::<IAudioSessionControl2>() else { continue };
            let Ok(volume) = ctl.cast::<ISimpleAudioVolume>() else { continue };
            let meter = ctl.cast::<IAudioMeterInformation>().ok();
            let system = ctl2.IsSystemSoundsSession() == S_OK;
            if system {
                if with_system {
                    out.push(Session { key: SYSTEM_KEY.into(), pid: 0, device: device.clone(), active, exe: None, system, volume, meter });
                }
                continue;
            }
            let pid = ctl2.GetProcessId().unwrap_or(0);
            let Some(exe) = exe_path(pid) else { continue };
            out.push(Session { key: key_for_exe(&exe), pid, device: device.clone(), active, exe: Some(exe), system, volume, meter });
        }
        Ok(())
    }
}

/// As sessões de todas as saídas ativas (a padrão primeiro). Um app mandado pro fone, por
/// exemplo, só aparece na sessão do fone, então não dá pra olhar só a saída padrão.
/// Os "sons do sistema" vêm só da saída padrão.
fn sessions() -> R<Vec<Session>> {
    let en = enumerator()?;
    let mut out = Vec::new();
    unsafe {
        let default = en.GetDefaultAudioEndpoint(eRender, eConsole).map_err(err)?;
        let default_id = device_id(&default);
        device_sessions(&default, true, &mut out)?;
        let col = en.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE).map_err(err)?;
        for i in 0..col.GetCount().map_err(err)? {
            let Ok(dev) = col.Item(i) else { continue };
            if device_id(&dev) == default_id {
                continue;
            }
            let _ = device_sessions(&dev, false, &mut out);
        }
    }
    Ok(out)
}

pub fn get_state() -> R<MixerState> {
    let dev = default_device()?;
    unsafe {
        let ep: IAudioEndpointVolume = dev.Activate(CLSCTX_ALL, None).map_err(err)?;
        let master = ep.GetMasterVolumeLevelScalar().map_err(err)?;
        let master_muted = ep.GetMute().map(|b| b.as_bool()).unwrap_or(false);
        let master_peak = dev
            .Activate::<IAudioMeterInformation>(CLSCTX_ALL, None)
            .and_then(|m| m.GetPeakValue())
            .unwrap_or(0.0);

        let mut apps: Vec<AppInfo> = Vec::new();
        let mut index: HashMap<String, usize> = HashMap::new();
        let mut active_seen: Vec<String> = Vec::new();
        // Pra dizer pra onde cada app foi mandado (se a fábrica não existir, só não mostramos).
        let route_for = |pid: u32| cached_route(pid);
        for s in sessions()? {
            let peak = s.meter.as_ref().and_then(|m| m.GetPeakValue().ok()).unwrap_or(0.0);
            let volume = s.volume.GetMasterVolume().unwrap_or(1.0);
            let muted = s.volume.GetMute().map(|b| b.as_bool()).unwrap_or(false);
            let i = match index.get(&s.key) {
                Some(&i) => {
                    let a = &mut apps[i];
                    a.peak = a.peak.max(peak);
                    if s.active && !active_seen.contains(&s.key) {
                        a.playing_on = s.device.clone();
                        active_seen.push(s.key.clone());
                    }
                    i
                }
                None => {
                    if s.active {
                        active_seen.push(s.key.clone());
                    }
                    let (name, icon) = match &s.exe {
                        Some(p) => exe_meta(p),
                        None => ("Sons do sistema".to_string(), None),
                    };
                    index.insert(s.key.clone(), apps.len());
                    apps.push(AppInfo {
                        key: s.key.clone(),
                        name,
                        icon,
                        volume,
                        muted,
                        peak,
                        system: s.system,
                        route: if s.pid != 0 { route_for(s.pid) } else { None },
                        playing_on: s.device.clone(),
                        outputs: Vec::new(),
                    });
                    apps.len() - 1
                }
            };
            // Várias sessões do mesmo app na mesma saída (abas, janelas) viram uma linha só.
            let outs = &mut apps[i].outputs;
            match outs.iter_mut().find(|o| o.device == s.device) {
                Some(o) => o.peak = o.peak.max(peak),
                None => outs.push(AppOut { device: s.device.clone(), volume, muted, peak }),
            }
        }
        apps.sort_by(|a, b| a.system.cmp(&b.system).then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase())));

        let default_id = device_id(&dev).unwrap_or_default();
        let device = device_name(&dev);
        let kind = device_kind(&dev);
        let mut outputs = vec![OutState {
            id: default_id.clone(),
            name: device.clone(),
            kind,
            default: true,
            volume: master,
            muted: master_muted,
            peak: master_peak,
        }];
        let mut ids: Vec<String> = Vec::new();
        for a in &apps {
            for o in &a.outputs {
                if o.device != default_id && !ids.contains(&o.device) {
                    ids.push(o.device.clone());
                }
            }
        }
        for id in ids {
            if let Some(o) = output_state(&id) {
                outputs.push(o);
            }
        }

        Ok(MixerState { mic: mic_state(), device, device_id: default_id, device_kind: kind, master, master_muted, master_peak, apps, outputs })
    }
}

/// `device`: só a sessão do app nessa saída; None = em todas.
pub fn set_app_volume(key: &str, volume: f32, device: Option<&str>) -> R<()> {
    let v = volume.clamp(0.0, 1.0);
    for s in sessions()?.into_iter().filter(|s| s.key == key && device.map_or(true, |d| s.device == d)) {
        unsafe {
            s.volume.SetMasterVolume(v, std::ptr::null()).map_err(err)?;
        }
    }
    Ok(())
}

pub fn set_app_mute(key: &str, muted: bool, device: Option<&str>) -> R<()> {
    for s in sessions()?.into_iter().filter(|s| s.key == key && device.map_or(true, |d| s.device == d)) {
        unsafe {
            s.volume.SetMute(muted, std::ptr::null()).map_err(err)?;
        }
    }
    Ok(())
}

// ---------- volume de uma saída qualquer (não só a padrão) ----------

/// Nome e tipo de cada saída: ler o "property store" a cada 150 ms seria desperdício.
static DEVICE_META: LazyLock<Mutex<HashMap<String, (String, &'static str)>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn device_by_id(id: &str) -> R<IMMDevice> {
    let w = wide(id);
    unsafe { enumerator()?.GetDevice(PCWSTR(w.as_ptr())).map_err(err) }
}

fn output_state(id: &str) -> Option<OutState> {
    let dev = device_by_id(id).ok()?;
    let (name, kind) = DEVICE_META
        .lock()
        .unwrap()
        .entry(id.to_string())
        .or_insert_with(|| (device_name(&dev), device_kind(&dev)))
        .clone();
    unsafe {
        let ep: IAudioEndpointVolume = dev.Activate(CLSCTX_ALL, None).ok()?;
        Some(OutState {
            id: id.to_string(),
            name,
            kind,
            default: false,
            volume: ep.GetMasterVolumeLevelScalar().ok()?,
            muted: ep.GetMute().map(|b| b.as_bool()).unwrap_or(false),
            peak: dev
                .Activate::<IAudioMeterInformation>(CLSCTX_ALL, None)
                .and_then(|m| m.GetPeakValue())
                .unwrap_or(0.0),
        })
    }
}

pub fn set_output_volume(id: &str, volume: f32) -> R<()> {
    let dev = device_by_id(id)?;
    unsafe {
        let ep: IAudioEndpointVolume = dev.Activate(CLSCTX_ALL, None).map_err(err)?;
        ep.SetMasterVolumeLevelScalar(volume.clamp(0.0, 1.0), std::ptr::null()).map_err(err)
    }
}

pub fn set_output_mute(id: &str, muted: bool) -> R<()> {
    let dev = device_by_id(id)?;
    unsafe {
        let ep: IAudioEndpointVolume = dev.Activate(CLSCTX_ALL, None).map_err(err)?;
        ep.SetMute(muted, std::ptr::null()).map_err(err)
    }
}

pub fn set_master_volume(volume: f32) -> R<()> {
    let dev = default_device()?;
    unsafe {
        let ep: IAudioEndpointVolume = dev.Activate(CLSCTX_ALL, None).map_err(err)?;
        ep.SetMasterVolumeLevelScalar(volume.clamp(0.0, 1.0), std::ptr::null()).map_err(err)
    }
}

pub fn set_master_mute(muted: bool) -> R<()> {
    let dev = default_device()?;
    unsafe {
        let ep: IAudioEndpointVolume = dev.Activate(CLSCTX_ALL, None).map_err(err)?;
        ep.SetMute(muted, std::ptr::null()).map_err(err)
    }
}
