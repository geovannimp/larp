//! Apex Neural Rendering's frame generation (ANR FG), through the provider's
//! own NGX-compatible D3D12 exports.
//!
//! The provider is user-installed: copy the complete `dlssg` directory of the
//! official FG-V.B20 add-on (`anr-fg-V.B20-addon.zip`, SHA-256
//! `750885d982b0e58e815004da698999f3b85f20c84a28c33cc15ae54e555f70ae`) to
//! `<larp.exe dir>\anr\dlssg\`, renaming **only** `nvngx_dlssg.dll` to
//! `anr_fg.dll` inside it. Check the archive's digest against the release
//! before extracting: the provider is third-party code. LARP verifies its
//! Authenticode signature before loading it (the official DLL is EV-signed
//! by Apex Compute), and nothing here downloads, unzips or searches
//! elsewhere for it.
//!
//! A distinct basename keeps NVIDIA's own NGX lookup, its loaded-version
//! diagnostic and the built-in MFG module scan away from ANR. This module
//! never calls [`crate::dlss::ngx`]: the provider's exports are bound from
//! its DLL by path ([`prepare`]), and the parameter map the provider writes
//! through is our own ([`Map::msvc`]), not NVIDIA's core object.

use std::collections::HashMap;
use std::ffi::{CStr, c_char, c_void};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::{ID3D12Device, ID3D12GraphicsCommandList, ID3D12Resource};
use windows::core::Interface;

use crate::dlss::{
    CreateFeature, DestroyParams, EvaluateFeature, Map, NGX_FEATURE_FRAME_GENERATION, NGX_VERSION_API, Params,
    ReleaseFeature, result_text, succeeded,
};

/// The success code the provider expects from a parameter getter.
const NGX_SUCCESS: u32 = 0x1;

/// `NVSDK_NGX_Result_Fail`, which our map answers for a value it cannot give.
const NGX_FAIL: u32 = 0xBAD0_0000;

/// The replay host's application ID: a project ID needs NVIDIA's updater,
/// which Wine prefixes do not have.
const APP_ID: u64 = 1;

/// The most generated frames one real frame may carry (a 6x rate).
const MOST_GENERATED: u32 = 5;

/// `NVSDK_NGX_D3D12_Init_Ext`, the provider's own entry (Win64 `__cdecl`).
type InitExt = unsafe extern "C" fn(u64, *const u16, *mut c_void, u32, *const c_void) -> u32;

/// `NVSDK_NGX_D3D12_PopulateParameters_Impl`: fills a map with the
/// provider's values. Its signature is [`DestroyParams`]'s.
type PopulateParameters = DestroyParams;

/// The path the provider's DLL must be at: a fixed path beside the program.
/// There is no fallback folder, model-directory search or download.
pub(crate) fn provider_path() -> Result<PathBuf, String> {
    let exe = std::env::current_exe()
        .map_err(|e| format!("ANR frame generation: the program's folder is not known ({e})"))?;
    let dir = exe
        .parent()
        .ok_or_else(|| "ANR frame generation: the program has no folder".to_owned())?;
    provider_path_beside(dir)
}

/// [`provider_path`] beside a given program folder, for the tests.
fn provider_path_beside(dir: &Path) -> Result<PathBuf, String> {
    let path = dir.join("anr").join("dlssg").join("anr_fg.dll");
    if !path.is_file() {
        return Err(format!(
            "ANR frame generation: {} is missing; install Apex ANR FG as anr\\dlssg\\anr_fg.dll beside larp.exe",
            path.display()
        ));
    }
    Ok(path)
}

/// The loaded provider and what its DLL exports.
struct Provider {
    /// Kept for the process's lifetime: an initialised provider is never
    /// unloaded.
    _library: Library,
    init: InitExt,
    create: CreateFeature,
    evaluate: EvaluateFeature,
    release: ReleaseFeature,
    populate: Option<PopulateParameters>,
    /// `DLSSG.MultiFrameCountMax` as the provider reported it, clamped to
    /// [`MOST_GENERATED`]; 1 where it reported none.
    cap: u32,
}

// SAFETY: a module handle and function pointers into it, which outlive the
// process's device (`Provider` is only ever held by [`PROVIDER`]).
unsafe impl Send for Provider {}
// SAFETY: as above; calls into the provider go under [`LOCK`].
unsafe impl Sync for Provider {}

/// A module `LoadLibraryExW` loaded, freed when this drops.
struct Library(windows_sys::Win32::Foundation::HMODULE);

impl Drop for Library {
    fn drop(&mut self) {
        // SAFETY: this owns the reference `LoadLibraryExW` took.
        unsafe { windows_sys::Win32::Foundation::FreeLibrary(self.0) };
    }
}

// SAFETY: a module handle.
unsafe impl Send for Library {}
// SAFETY: as above.
unsafe impl Sync for Library {}

static PROVIDER: OnceLock<Result<Provider, String>> = OnceLock::new();

/// The initialised cap ([`MOST_GENERATED`] at most); 0 until [`prepare`]
/// succeeds.
static CAP: AtomicU32 = AtomicU32::new(0);

/// The provider's calls are not thread-safe: every one goes under this,
/// distinct from NVIDIA NGX's lock.
static LOCK: Mutex<()> = Mutex::new(());

fn lock() -> std::sync::MutexGuard<'static, ()> {
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// Initialises the provider on the host device and returns its generated
/// frames per real frame: its `DLSSG.MultiFrameCountMax`, clamped, or 1
/// where it reports none.
///
/// The one host device is the process's: the result is cached, and a
/// failure is reported again to every caller. No shader or pipeline cache
/// is involved.
pub(crate) fn prepare(device: &ID3D12Device) -> Result<u32, String> {
    let provider = PROVIDER.get_or_init(|| load(device));
    match provider {
        Ok(provider) => {
            CAP.store(provider.cap, Ordering::Release);
            Ok(provider.cap)
        }
        Err(why) => Err(why.clone()),
    }
}

/// The initialised cap, a read-only snapshot; None until [`prepare`]
/// succeeds.
pub(crate) fn max_generated() -> Option<u32> {
    match CAP.load(Ordering::Acquire) {
        0 => None,
        cap => Some(cap),
    }
}

/// The provider [`prepare`] made, or why it is not there.
fn prepared() -> Result<&'static Provider, String> {
    match PROVIDER.get() {
        Some(Ok(provider)) => Ok(provider),
        Some(Err(why)) => Err(why.clone()),
        None => Err("ANR frame generation: the provider was not prepared".to_owned()),
    }
}

/// Loads and initialises the provider, reads its cap, and keeps it.
fn load(device: &ID3D12Device) -> Result<Provider, String> {
    let path = provider_path()?;
    let _held = lock();
    verify_signature(&path).map_err(|why| format!("ANR frame generation: {why}"))?;
    let module = load_module(&path)?;
    let library = Library(module);
    let init = export::<InitExt>(module, c"NVSDK_NGX_D3D12_Init_Ext")
        .map_err(|why| format!("ANR frame generation: {}: {why}", path.display()))?;
    let create = export::<CreateFeature>(module, c"NVSDK_NGX_D3D12_CreateFeature")
        .map_err(|why| format!("ANR frame generation: {}: {why}", path.display()))?;
    let evaluate = export::<EvaluateFeature>(module, c"NVSDK_NGX_D3D12_EvaluateFeature")
        .map_err(|why| format!("ANR frame generation: {}: {why}", path.display()))?;
    let release = export::<ReleaseFeature>(module, c"NVSDK_NGX_D3D12_ReleaseFeature")
        .map_err(|why| format!("ANR frame generation: {}: {why}", path.display()))?;
    // Optional: without it the creation parameters below are all the
    // provider gets, and it reports no cap.
    let populate = export::<PopulateParameters>(module, c"NVSDK_NGX_D3D12_PopulateParameters_Impl").ok();
    let temp = temp_path()
        .map_err(|e| format!("ANR frame generation: {}: Windows temporary directory lookup failed ({e})", path.display()))?;
    // SAFETY: the provider's export of this signature; the device is the
    // host's live one and the paths live for the call.
    let result = unsafe {
        init(
            APP_ID,
            temp.as_ptr(),
            device.as_raw(),
            NGX_VERSION_API,
            std::ptr::null(),
        )
    };
    if !succeeded(result) {
        // The provider was entered: what it did to itself is not undone.
        std::mem::forget(library);
        return Err(format!(
            "ANR frame generation: {}: Init_Ext failed: {}",
            path.display(),
            result_text(result)
        ));
    }
    let cap = reported_cap(populate);
    Ok(Provider { _library: library, init, create, evaluate, release, populate, cap })
}

/// The provider's cap: its `DLSSG.MultiFrameCountMax` after a successful
/// populate, clamped to [`MOST_GENERATED`] when positive; 1 where the
/// export is absent, fails, or reports none.
fn reported_cap(populate: Option<PopulateParameters>) -> u32 {
    let Some(populate) = populate else { return 1 };
    // The map is ours and stays local to this call; the provider's export
    // only writes through its table.
    let map = Box::new(MsvcParams::new());
    let raw = params_of(&map);
    // SAFETY: a live map of exactly this layout, and one call at a time
    // under [`lock`].
    let map = unsafe { Map::msvc(raw) };
    // SAFETY: the provider's export of this signature and a live map.
    let result = unsafe { populate(map.params) };
    let reported = if succeeded(result) {
        map.get_u32(c"DLSSG.MultiFrameCountMax")
    } else {
        map.reset();
        None
    };
    cap(reported)
}

/// A reported count as the frames ANR generates for one real frame: none,
/// a failure or zero means one; a positive count is clamped to
/// [`MOST_GENERATED`].
fn cap(reported: Option<u32>) -> u32 {
    reported.unwrap_or(0).clamp(1, MOST_GENERATED)
}

fn load_module(path: &Path) -> Result<windows_sys::Win32::Foundation::HMODULE, String> {
    use windows_sys::Win32::System::LibraryLoader::{
        LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
    };
    let file = wide(path);
    // Its own folder and System32 only, never the current folder or a
    // global search path.
    // SAFETY: a NUL-terminated full path.
    let module = unsafe {
        LoadLibraryExW(
            file.as_ptr(),
            std::ptr::null_mut(),
            LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32,
        )
    };
    if module.is_null() {
        return Err(format!(
            "ANR frame generation: {} did not load ({})",
            path.display(),
            std::io::Error::last_os_error()
        ));
    }
    Ok(module)
}

/// SHA-256 of Apex Compute's certificate's SubjectPublicKeyInfo.
///
/// A valid Authenticode chain only proves that *some* trusted publisher
/// signed the file. A patched provider re-signed with any other trusted
/// certificate would still pass that check, so the signer's key is pinned
/// too: only the official Apex Compute EV key may load. The public key is
/// hashed rather than the certificate so a renewed certificate with the
/// same key keeps working.
///
/// The pin is the trust anchor. Revocation is intentionally not checked
/// during load (WTD_REVOKE_NONE, cache-only, no network), so an offline
/// launch never fails on an unreachable revocation endpoint.
const APEX_SPKI_SHA256: [u8; 32] = [
    0xd5, 0x49, 0x53, 0x0c, 0x4e, 0x18, 0x6a, 0x77, 0x6b, 0x28, 0xfd, 0xae, 0x0b, 0xa6, 0x39, 0x14, 0xb3, 0x96,
    0xb2, 0xa1, 0x98, 0x3c, 0x0e, 0xaa, 0x5c, 0x77, 0x5c, 0xc8, 0x5a, 0x8c, 0x19, 0x1e,
];

/// Whether the provider file carries a valid Authenticode signature from
/// the pinned Apex Compute key, as the Streamline interposer's check does
/// (`crate::slfg`). The official FG-V.B20 DLL is EV-signed by Apex
/// Compute; a file signed by any other publisher — including a re-signed
/// copy — is neither loaded nor initialised.
fn verify_signature(path: &Path) -> Result<(), String> {
    use windows_sys::Win32::Security::WinTrust::*;
    let file = wide(path);
    let mut info = WINTRUST_FILE_INFO {
        cbStruct: size_of::<WINTRUST_FILE_INFO>() as u32,
        pcwszFilePath: file.as_ptr(),
        hFile: std::ptr::null_mut(),
        pgKnownSubject: std::ptr::null_mut(),
    };
    let mut data = WINTRUST_DATA {
        cbStruct: size_of::<WINTRUST_DATA>() as u32,
        dwUIChoice: WTD_UI_NONE,
        fdwRevocationChecks: WTD_REVOKE_NONE,
        dwUnionChoice: WTD_CHOICE_FILE,
        Anonymous: WINTRUST_DATA_0 { pFile: &mut info },
        dwStateAction: WTD_STATEACTION_VERIFY,
        dwProvFlags: WTD_CACHE_ONLY_URL_RETRIEVAL | WTD_REVOCATION_CHECK_NONE,
        ..Default::default()
    };
    let mut action = WINTRUST_ACTION_GENERIC_VERIFY_V2;
    // SAFETY: filled structures that live through both calls.
    let code = unsafe { WinVerifyTrust(std::ptr::null_mut(), &mut action, (&raw mut data).cast()) };
    // The pin must come from the state this verification produced, so it is
    // read before the state is closed and describes the signature that was
    // actually validated. `WinVerifyTrust` filled `hWVTStateData`.
    let pin = match code {
        0 => pin_signer(&data),
        _ => Ok(()),
    };
    data.dwStateAction = WTD_STATEACTION_CLOSE;
    // SAFETY: as above; closes the state the first call opened, on every
    // path, and owns no other handle.
    unsafe { WinVerifyTrust(std::ptr::null_mut(), &mut action, (&raw mut data).cast()) };
    if code != 0 {
        return Err(format!("{} is not validly signed ({code:#x})", path.display()));
    }
    pin.map_err(|why| format!("{}: {why}", path.display()))
}

/// Checks that the primary signer of the WinTrust state is Apex Compute's
/// pinned key, by hashing its SubjectPublicKeyInfo.
///
/// The chain has already verified; this is what refuses a file signed by a
/// different trusted publisher. The returned error names the signer for
/// diagnosis, but the hash is the decision.
fn pin_signer(data: &windows_sys::Win32::Security::WinTrust::WINTRUST_DATA) -> Result<(), String> {
    use windows_sys::Win32::Security::Cryptography::{
        CALG_SHA_256, CryptHashPublicKeyInfo, X509_ASN_ENCODING,
    };
    use windows_sys::Win32::Security::WinTrust::{
        CRYPT_PROVIDER_CERT, WTHelperGetProvCertFromChain, WTHelperGetProvSignerFromChain,
        WTHelperProvDataFromStateData,
    };

    if data.hWVTStateData.is_null() {
        return Err("the signature check left no state to read the signer from".to_owned());
    }
    // SAFETY: `hWVTStateData` is the live state the verification above
    // opened; the helpers borrow from it only for this call.
    let provider = unsafe { WTHelperProvDataFromStateData(data.hWVTStateData) };
    if provider.is_null() {
        return Err("the signature check reported no signer".to_owned());
    }
    // The primary signer is the one `WinVerifyTrust` validates; secondary
    // signatures on a multiply signed file are not considered.
    // SAFETY: a live provider data block from the state.
    let signer = unsafe { WTHelperGetProvSignerFromChain(provider, 0, 0, 0) };
    if signer.is_null() {
        return Err("the signature check reported no signer".to_owned());
    }
    // SAFETY: a live signer block from the state.
    let cert = unsafe { WTHelperGetProvCertFromChain(signer, 0) };
    if cert.is_null() {
        return Err("the signature check reported no signer certificate".to_owned());
    }
    // SAFETY: a live provider certificate from the state.
    let cert: CRYPT_PROVIDER_CERT = unsafe { *cert };
    if cert.pCert.is_null() {
        return Err("the signer has no certificate".to_owned());
    }
    let subject = signer_subject(cert.pCert);
    // SAFETY: a live certificate context from the state.
    let info = unsafe { (*cert.pCert).pCertInfo };
    if info.is_null() {
        return Err(format!("its signer {} has no certificate details", subject_name(&subject)));
    }
    let mut hash = [0u8; 32];
    let mut hash_len = hash.len() as u32;
    // SAFETY: a live certificate's public key info, and a buffer of the
    // length handed in; SHA-256 is exactly 32 bytes.
    let hashed = unsafe {
        CryptHashPublicKeyInfo(
            0,
            CALG_SHA_256,
            0,
            X509_ASN_ENCODING,
            std::ptr::addr_of!((*info).SubjectPublicKeyInfo),
            hash.as_mut_ptr(),
            &mut hash_len,
        )
    };
    if hashed == 0 {
        return Err(format!(
            "its signer {} has a public key that could not be hashed ({})",
            subject_name(&subject),
            std::io::Error::last_os_error()
        ));
    }
    if hash_len != hash.len() as u32 || hash != APEX_SPKI_SHA256 {
        return Err(format!(
            "its signer {} is not Apex Compute (public key SHA-256 {}); a re-signed or other publisher's copy is refused",
            subject_name(&subject),
            hex(&hash)
        ));
    }
    Ok(())
}

/// The signer certificate's simple display name, for error messages only.
fn signer_subject(cert: *const windows_sys::Win32::Security::Cryptography::CERT_CONTEXT) -> Option<String> {
    use windows_sys::Win32::Security::Cryptography::{CERT_NAME_SIMPLE_DISPLAY_TYPE, CertGetNameStringW};
    let mut name = [0u16; 256];
    // SAFETY: a live certificate context; the buffer is writable for its
    // given length.
    let len = unsafe {
        CertGetNameStringW(
            cert,
            CERT_NAME_SIMPLE_DISPLAY_TYPE,
            0,
            std::ptr::null(),
            name.as_mut_ptr(),
            name.len() as u32,
        )
    };
    if len <= 1 || len as usize > name.len() {
        return None;
    }
    Some(String::from_utf16_lossy(&name[..len as usize - 1]))
}

/// A signer subject for an error, or a neutral phrase.
fn subject_name(subject: &Option<String>) -> &str {
    match subject {
        Some(subject) if !subject.is_empty() => subject,
        _ => "unknown",
    }
}

/// Lowercase hex, for an error's computed digest.
fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The export `name` of `module`, as the header's signature.
fn export<T>(module: windows_sys::Win32::Foundation::HMODULE, name: &CStr) -> Result<T, String> {
    use windows_sys::Win32::System::LibraryLoader::GetProcAddress;
    // SAFETY: a loaded module and a NUL-terminated name.
    let found = unsafe { GetProcAddress(module, name.as_ptr().cast()) }
        .ok_or_else(|| format!("it has no {}", name.to_string_lossy()))?;
    // SAFETY: the export of that name has the header's signature.
    Ok(unsafe { std::mem::transmute_copy::<_, T>(&found) })
}

/// A UTF-16 string, terminated.
fn wide(path: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    path.as_os_str().encode_wide().chain(Some(0)).collect()
}

fn temp_path() -> std::io::Result<[u16; 261]> {
    // GetTempPathW's maximum size is MAX_PATH + 1, including the NUL.
    let mut path = [0; 261];
    // SAFETY: the buffer is writable for its given length.
    let len = unsafe { windows_sys::Win32::Storage::FileSystem::GetTempPathW(path.len() as u32, path.as_mut_ptr()) };
    if len == 0 {
        return Err(std::io::Error::last_os_error());
    }
    if len as usize >= path.len() {
        return Err(std::io::Error::other("the temporary path is too long"));
    }
    Ok(path)
}

/// A provider feature: the map its evaluations write through, its handle,
/// and the real-output picture of its frame.
pub(crate) struct Feature {
    /// The provider's map, boxed before the DLL ever sees it; the provider
    /// keeps no pointer of its own to the box, which lives until the
    /// feature's [`Drop`].
    map: Box<MsvcParams>,
    handle: *mut c_void,
    provider: &'static Provider,
    real: ID3D12Resource,
    picture: (u32, u32, i32),
}

// SAFETY: the map's `UnsafeCell` is reached only under [`LOCK`], by
// `make`, `evaluate` and `Drop`; the handle is the provider's and the
// resource is COM's. A feature may be retired from the pacer's thread, so
// its release there must be serialized the same way.
unsafe impl Send for Feature {}
// SAFETY: all map mutation and provider calls are serialized by the module lock.
unsafe impl Sync for Feature {}

impl Feature {
    /// Makes the provider's feature on the open `list` for pictures of
    /// `picture` (width, height and `DXGI_FORMAT` as its `.0`) and inputs of
    /// `render`, with HDR colours when `hdr`; `real` receives the real
    /// frame when the provider is asked for it.
    pub(crate) fn make(
        list: &ID3D12GraphicsCommandList,
        picture: (u32, u32, i32),
        render: [u32; 2],
        hdr: bool,
        real: ID3D12Resource,
    ) -> Result<Self, String> {
        let provider = prepared()?;
        let _held = lock();
        let map = Box::new(MsvcParams::new());
        let raw = params_of(&map);
        // SAFETY: a live map of exactly this layout, and one call at a time
        // under [`lock`].
        let map_view = unsafe { Map::msvc(raw) };
        if let Some(populate) = provider.populate {
            // SAFETY: the provider's export of this signature and a live
            // map.
            let result = unsafe { populate(map_view.params) };
            if !succeeded(result) {
                // The export is optional: what it wrote before failing is
                // dropped, and the explicit values below stand.
                map_view.reset();
            }
        }
        map_view.set_u32(c"CreationNodeMask", 1);
        map_view.set_u32(c"VisibilityNodeMask", 1);
        map_view.set_u32(c"Width", picture.0);
        map_view.set_u32(c"Height", picture.1);
        map_view.set_u32(c"DLSSG.Width", picture.0);
        map_view.set_u32(c"DLSSG.Height", picture.1);
        map_view.set_u32(c"DLSSG.BackbufferFormat", picture.2 as u32);
        map_view.set_u32(c"DLSSG.InternalWidth", render[0]);
        map_view.set_u32(c"DLSSG.InternalHeight", render[1]);
        map_view.set_u32(c"DLSSG.DynamicResolution", 0);
        map_view.set_u32(c"DLSSG.ColorBuffersHDR", u32::from(hdr));
        let mut handle = std::ptr::null_mut();
        // SAFETY: an open list of LARP's, the provider's feature kind, a
        // live map and its out pointer; one call at a time under [`lock`].
        let result = unsafe {
            (provider.create)(
                list.as_raw(),
                NGX_FEATURE_FRAME_GENERATION,
                map_view.params,
                &mut handle,
            )
        };
        if !succeeded(result) || handle.is_null() {
            return Err(format!(
                "ANR frame generation: CreateFeature returned {}",
                result_text(result)
            ));
        }
        Ok(Self { map, handle, provider, real, picture })
    }

    /// The picture the provider writes the real frame into.
    pub(crate) fn real_output(&self) -> &ID3D12Resource {
        &self.real
    }

    /// Lets `write` fill the frame's map, then asks the provider to make
    /// generated frame `index` on `list`; the result code.
    ///
    /// The map's host-owned values (the picture's size and format, and this
    /// feature's real output) are written after `write`, so a scratch value
    /// there cannot displace them.
    ///
    /// # Safety
    /// `write` must use the map, including any copy or raw pointer derived
    /// from it, only during the callback while the provider lock is held.
    /// The list must be open, and the feature and the values referenced
    /// by the map must live until that recording is discarded or finishes
    /// on the GPU.
    pub(crate) unsafe fn evaluate(
        &self,
        list: &ID3D12GraphicsCommandList,
        write: impl FnOnce(Map),
    ) -> u32 {
        let _held = lock();
        // SAFETY: a live map of exactly this layout, and this call is the
        // only user of it while [`lock`] is held.
        let map = unsafe { Map::msvc(params_of(&self.map)) };
        write(map);
        map.set_u32(c"Width", self.picture.0);
        map.set_u32(c"Height", self.picture.1);
        map.set_u32(c"DLSSG.Width", self.picture.0);
        map.set_u32(c"DLSSG.Height", self.picture.1);
        map.set_u32(c"DLSSG.BackbufferFormat", self.picture.2 as u32);
        map.set_resource(c"DLSSG.OutputReal", self.real.as_raw());
        // SAFETY: an open list of LARP's, a live feature and its map; the
        // values the map points to live until the list runs (the caller's
        // contract for `write`).
        unsafe {
            (self.provider.evaluate)(
                list.as_raw(),
                self.handle,
                map.params,
                std::ptr::null(),
            )
        }
    }
}

impl Drop for Feature {
    fn drop(&mut self) {
        let _held = lock();
        if !self.handle.is_null() {
            // SAFETY: a live feature of this provider; released once, after
            // the shared frame-generation retirement fence.
            unsafe { (self.provider.release)(self.handle) };
        }
        // The map and the real picture drop after the provider is done
        // with them.
    }
}

/// What a parameter holds: a number, or a pointer of one kind (or of no
/// particular kind).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Number,
    D3d11,
    D3d12,
    Any,
}

#[derive(Clone, Copy)]
struct Value {
    kind: Kind,
    /// Every NGX number type converts to and from `f64` (the provider's own
    /// map stores doubles the same way).
    number: f64,
    pointer: *mut c_void,
}

impl Value {
    fn number(number: f64) -> Self {
        Self { kind: Kind::Number, number, pointer: std::ptr::null_mut() }
    }

    fn pointer(pointer: *mut c_void, kind: Kind) -> Self {
        Self { kind, number: 0.0, pointer }
    }
}

/// A host-owned `NVSDK_NGX_Parameter`: a typed vtable first, then the
/// values by name. The provider writes and reads it through [`VTABLE`],
/// which lists the overloads in the order MSVC lays them out
/// ([`crate::dlss`]'s `LAYOUTS[0]`).
#[repr(C)]
struct MsvcParams {
    vtable: *const Vtbl,
    values: std::cell::UnsafeCell<HashMap<Vec<u8>, Value>>,
}

impl MsvcParams {
    fn new() -> Self {
        Self {
            vtable: &VTABLE,
            values: std::cell::UnsafeCell::new(HashMap::new()),
        }
    }
}

/// The map's pointer to one of our objects.
fn params_of(map: &MsvcParams) -> *mut Params {
    std::ptr::from_ref(map).cast_mut().cast()
}

type SetU64 = unsafe extern "C" fn(*mut Params, *const c_char, u64);
type SetF32 = unsafe extern "C" fn(*mut Params, *const c_char, f32);
type SetF64 = unsafe extern "C" fn(*mut Params, *const c_char, f64);
type SetU32 = unsafe extern "C" fn(*mut Params, *const c_char, u32);
type SetI32 = unsafe extern "C" fn(*mut Params, *const c_char, i32);
type SetD3d11 = unsafe extern "C" fn(*mut Params, *const c_char, *mut c_void);
type SetD3d12 = unsafe extern "C" fn(*mut Params, *const c_char, *mut c_void);
type SetPointer = unsafe extern "C" fn(*mut Params, *const c_char, *mut c_void);
type GetU64 = unsafe extern "C" fn(*const Params, *const c_char, *mut u64) -> u32;
type GetF32 = unsafe extern "C" fn(*const Params, *const c_char, *mut f32) -> u32;
type GetF64 = unsafe extern "C" fn(*const Params, *const c_char, *mut f64) -> u32;
type GetU32 = unsafe extern "C" fn(*const Params, *const c_char, *mut u32) -> u32;
type GetI32 = unsafe extern "C" fn(*const Params, *const c_char, *mut i32) -> u32;
type GetD3d11 = unsafe extern "C" fn(*const Params, *const c_char, *mut *mut c_void) -> u32;
type GetD3d12 = unsafe extern "C" fn(*const Params, *const c_char, *mut *mut c_void) -> u32;
type GetPointer = unsafe extern "C" fn(*const Params, *const c_char, *mut *mut c_void) -> u32;
type Reset = unsafe extern "C" fn(*mut Params);

/// `NVSDK_NGX_Parameter`'s virtuals, in the order MSVC places the
/// declarations: the eight `Set`, the eight `Get`, then `Reset`
/// (`nvsdk_ngx_params.h`).
#[repr(C)]
struct Vtbl {
    set_pointer: SetPointer,
    set_d3d12: SetD3d12,
    set_d3d11: SetD3d11,
    set_i32: SetI32,
    set_u32: SetU32,
    set_f64: SetF64,
    set_f32: SetF32,
    set_u64: SetU64,
    get_pointer: GetPointer,
    get_d3d12: GetD3d12,
    get_d3d11: GetD3d11,
    get_i32: GetI32,
    get_u32: GetU32,
    get_f64: GetF64,
    get_f32: GetF32,
    get_u64: GetU64,
    reset: Reset,
}

static VTABLE: Vtbl = Vtbl {
    set_pointer,
    set_d3d12,
    set_d3d11,
    set_i32,
    set_u32,
    set_f64,
    set_f32,
    set_u64,
    get_pointer,
    get_d3d12,
    get_d3d11,
    get_i32,
    get_u32,
    get_f64,
    get_f32,
    get_u64,
    reset,
};

// SAFETY: the provider calls with a live object of `MsvcParams`'s layout
// and serialized access (the feature's lock); the name is NUL-terminated.
unsafe fn set(this: *mut Params, name: *const c_char, value: Value) {
    if this.is_null() || name.is_null() {
        return;
    }
    // SAFETY: the caller's contract.
    let name = unsafe { CStr::from_ptr(name) }.to_bytes();
    // SAFETY: the map's values are only touched under the feature's lock.
    unsafe {
        let _ = with_values(this, |values| match values.get_mut(name) {
            Some(slot) => *slot = value,
            None => {
                // Only a name not seen before is copied.
                values.insert(name.to_vec(), value);
            }
        });
    }
}

// SAFETY: as `set`; `f` returns before the call returns, and no reference
// to a value leaves it.
unsafe fn with_values<T>(this: *mut Params, f: impl FnOnce(&mut HashMap<Vec<u8>, Value>) -> T) -> Option<T> {
    if this.is_null() {
        return None;
    }
    // SAFETY: the caller's contract: a live `MsvcParams`, serialized.
    let object = this.cast::<MsvcParams>();
    // SAFETY: as above; the `UnsafeCell` is what makes mutation from a
    // `&self`-shaped FFI call sound under that serialization.
    let values = unsafe { &mut *(*object).values.get() };
    Some(f(values))
}

// SAFETY: as `with_values`, read-only.
unsafe fn with_value<T>(this: *const Params, f: impl FnOnce(&HashMap<Vec<u8>, Value>) -> T) -> Option<T> {
    if this.is_null() {
        return None;
    }
    // SAFETY: as `with_values`.
    let object = this.cast::<MsvcParams>();
    // SAFETY: as `with_values`.
    let values = unsafe { &*(*object).values.get() };
    Some(f(values))
}

// SAFETY: `this` and `name` are the provider's arguments; a missing or
// of-another-kind value answers `NVSDK_NGX_Result_Fail` without writing
// `out`.
unsafe fn read_number<T>(
    this: *const Params,
    name: *const c_char,
    out: *mut T,
    convert: fn(f64) -> T,
) -> u32 {
    if this.is_null() || name.is_null() || out.is_null() {
        return NGX_FAIL;
    }
    // SAFETY: a NUL-terminated name.
    let name = unsafe { CStr::from_ptr(name) }.to_bytes();
    // SAFETY: as `with_value`.
    let found = unsafe { with_value(this, |values| values.get(name).copied()) }.flatten();
    match found {
        Some(Value { kind: Kind::Number, number, .. }) => {
            // SAFETY: `out` is the provider's writable pointer.
            unsafe { out.write(convert(number)) };
            NGX_SUCCESS
        }
        _ => NGX_FAIL,
    }
}

// SAFETY: as `read_number`; a pointer is given for a get of its own kind or
// of no kind, and a generic one for any pointer kind. A pointer set to null
// is a value, not a missing one.
unsafe fn read_pointer(
    this: *const Params,
    name: *const c_char,
    out: *mut *mut c_void,
    asked: Kind,
) -> u32 {
    if this.is_null() || name.is_null() || out.is_null() {
        return NGX_FAIL;
    }
    // SAFETY: a NUL-terminated name.
    let name = unsafe { CStr::from_ptr(name) }.to_bytes();
    // SAFETY: as `with_value`.
    let found = unsafe { with_value(this, |values| values.get(name).copied()) }.flatten();
    match found {
        Some(Value { kind, pointer, .. })
            if kind != Kind::Number && (asked == Kind::Any || kind == Kind::Any || kind == asked) =>
        {
            // SAFETY: `out` is the provider's writable pointer.
            unsafe { out.write(pointer) };
            NGX_SUCCESS
        }
        _ => NGX_FAIL,
    }
}

// SAFETY: as `set`.
unsafe extern "C" fn set_pointer(this: *mut Params, name: *const c_char, value: *mut c_void) {
    // SAFETY: the caller's arguments.
    unsafe { set(this, name, Value::pointer(value, Kind::Any)) };
}

// SAFETY: as `set`.
unsafe extern "C" fn set_d3d12(this: *mut Params, name: *const c_char, value: *mut c_void) {
    // SAFETY: the caller's arguments.
    unsafe { set(this, name, Value::pointer(value, Kind::D3d12)) };
}

// SAFETY: as `set`.
unsafe extern "C" fn set_d3d11(this: *mut Params, name: *const c_char, value: *mut c_void) {
    // SAFETY: the caller's arguments.
    unsafe { set(this, name, Value::pointer(value, Kind::D3d11)) };
}

// SAFETY: as `set`.
unsafe extern "C" fn set_i32(this: *mut Params, name: *const c_char, value: i32) {
    // SAFETY: the caller's arguments.
    unsafe { set(this, name, Value::number(f64::from(value))) };
}

// SAFETY: as `set`.
unsafe extern "C" fn set_u32(this: *mut Params, name: *const c_char, value: u32) {
    // SAFETY: the caller's arguments.
    unsafe { set(this, name, Value::number(f64::from(value))) };
}

// SAFETY: as `set`.
unsafe extern "C" fn set_f64(this: *mut Params, name: *const c_char, value: f64) {
    // SAFETY: the caller's arguments.
    unsafe { set(this, name, Value::number(value)) };
}

// SAFETY: as `set`.
unsafe extern "C" fn set_f32(this: *mut Params, name: *const c_char, value: f32) {
    // SAFETY: the caller's arguments.
    unsafe { set(this, name, Value::number(f64::from(value))) };
}

// SAFETY: as `set`.
unsafe extern "C" fn set_u64(this: *mut Params, name: *const c_char, value: u64) {
    // SAFETY: the caller's arguments.
    unsafe { set(this, name, Value::number(value as f64)) };
}

// SAFETY: as `read_number`.
unsafe extern "C" fn get_pointer(this: *const Params, name: *const c_char, out: *mut *mut c_void) -> u32 {
    // SAFETY: the caller's arguments.
    unsafe { read_pointer(this, name, out, Kind::Any) }
}

// SAFETY: as `read_number`.
unsafe extern "C" fn get_d3d12(this: *const Params, name: *const c_char, out: *mut *mut c_void) -> u32 {
    // SAFETY: the caller's arguments.
    unsafe { read_pointer(this, name, out, Kind::D3d12) }
}

// SAFETY: as `read_number`.
unsafe extern "C" fn get_d3d11(this: *const Params, name: *const c_char, out: *mut *mut c_void) -> u32 {
    // SAFETY: the caller's arguments.
    unsafe { read_pointer(this, name, out, Kind::D3d11) }
}

// SAFETY: as `read_number`.
unsafe extern "C" fn get_i32(this: *const Params, name: *const c_char, out: *mut i32) -> u32 {
    // SAFETY: the caller's arguments.
    unsafe { read_number(this, name, out, |number| number as i32) }
}

// SAFETY: as `read_number`.
unsafe extern "C" fn get_u32(this: *const Params, name: *const c_char, out: *mut u32) -> u32 {
    // SAFETY: the caller's arguments.
    unsafe { read_number(this, name, out, |number| number as u32) }
}

// SAFETY: as `read_number`.
unsafe extern "C" fn get_f64(this: *const Params, name: *const c_char, out: *mut f64) -> u32 {
    // SAFETY: the caller's arguments.
    unsafe { read_number(this, name, out, |number| number) }
}

// SAFETY: as `read_number`.
unsafe extern "C" fn get_f32(this: *const Params, name: *const c_char, out: *mut f32) -> u32 {
    // SAFETY: the caller's arguments.
    unsafe { read_number(this, name, out, |number| number as f32) }
}

// SAFETY: as `read_number`.
unsafe extern "C" fn get_u64(this: *const Params, name: *const c_char, out: *mut u64) -> u32 {
    // SAFETY: the caller's arguments.
    unsafe { read_number(this, name, out, |number| number as u64) }
}

// SAFETY: as `set`.
unsafe extern "C" fn reset(this: *mut Params) {
    // SAFETY: the caller's map; clearing it is the whole of `Reset`.
    unsafe {
        let _ = with_values(this, HashMap::clear);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A map's object, alive for the test's calls.
    struct Object(Box<MsvcParams>);

    impl Object {
        fn new() -> Self {
            Self(Box::new(MsvcParams::new()))
        }

        fn raw(&self) -> *mut Params {
            params_of(&self.0)
        }

        // SAFETY: `F` must be the extern signature at the given ABI slot.
        unsafe fn slot<F: Copy>(&self, index: usize) -> F {
            let table = self.0.vtable.cast::<*const c_void>();
            // SAFETY: this live object's vtable, with the caller's slot and signature.
            unsafe { std::mem::transmute_copy(&table.add(index).read()) }
        }
    }

    fn set_number(this: *mut Params, name: &CStr, number: f64) {
        // SAFETY: a live map and a NUL-terminated name.
        unsafe { (VTABLE.set_f64)(this, name.as_ptr(), number) };
    }
    #[test]
    fn numbers_are_read_as_any_number_type() {
        let object = Object::new();
        let this = object.raw();
        // SAFETY: absolute positions matching the Win64 NGX ABI, a live
        // map and NUL-terminated names.
        unsafe {
            object.slot::<SetU32>(4)(this, c"count".as_ptr(), 7);
            object.slot::<SetF32>(6)(this, c"half".as_ptr(), 2.5);
            object.slot::<SetI32>(3)(this, c"minus".as_ptr(), -3);
        }
        let mut count = 0u32;
        let mut half = 0u32;
        let mut minus = 0i32;
        let mut as_float = 0f32;
        // SAFETY: as above; each out lives for its call.
        unsafe {
            let get_u32 = object.slot::<GetU32>(12);
            assert_eq!(get_u32(this, c"count".as_ptr(), &mut count), 0x1);
            assert_eq!(object.slot::<GetF32>(14)(this, c"count".as_ptr(), &mut as_float), 0x1);
            assert_eq!(get_u32(this, c"half".as_ptr(), &mut half), 0x1);
            assert_eq!(object.slot::<GetI32>(11)(this, c"minus".as_ptr(), &mut minus), 0x1);
        }
        assert_eq!(count, 7);
        assert_eq!(as_float, 7.0);
        assert_eq!(half, 2);
        assert_eq!(minus, -3);
    }

    #[test]
    fn a_null_pointer_is_a_value_and_a_missing_one_is_not() {
        let object = Object::new();
        let this = object.raw();
        // SAFETY: a live map and NUL-terminated names.
        unsafe {
            (VTABLE.set_d3d12)(this, c"real".as_ptr(), std::ptr::null_mut());
        }
        let mut real: *mut c_void = std::ptr::dangling_mut();
        // SAFETY: as above; `real` lives for the call.
        let result = unsafe { (VTABLE.get_d3d12)(this, c"real".as_ptr(), &mut real) };
        assert_eq!(result, 0x1, "an explicitly set null is returned");
        assert!(real.is_null());

        let mut missing: *mut c_void = std::ptr::dangling_mut();
        // SAFETY: as above.
        let result = unsafe { (VTABLE.get_d3d12)(this, c"missing".as_ptr(), &mut missing) };
        assert!(!succeeded(result), "a missing value is a failure");
        assert_eq!(missing, std::ptr::dangling_mut(), "the out pointer is not written");
    }

    #[test]
    fn foreign_pointer_slots_keep_resource_kinds_and_return_ngx_success() {
        let object = Object::new();
        let this = object.raw();
        let d3d12 = 0x1234_5678usize as *mut c_void;
        let d3d11 = 0x8765_4321usize as *mut c_void;
        let opaque = std::ptr::dangling_mut();
        // SAFETY: absolute positions in the Win64 NGX parameter ABI, with
        // the exact signatures, a live map and NUL-terminated names.
        unsafe {
            let set_pointer = object.slot::<SetPointer>(0);
            let set_d3d12 = object.slot::<SetD3d12>(1);
            let set_d3d11 = object.slot::<SetD3d11>(2);
            let get_pointer = object.slot::<GetPointer>(8);
            let get_d3d12 = object.slot::<GetD3d12>(9);
            let get_d3d11 = object.slot::<GetD3d11>(10);
            set_pointer(this, c"opaque".as_ptr(), opaque);
            set_d3d12(this, c"twelve".as_ptr(), d3d12);
            set_d3d11(this, c"eleven".as_ptr(), d3d11);
            for (get, name, expected) in [
                (get_pointer, c"twelve", d3d12),
                (get_pointer, c"eleven", d3d11),
                (get_pointer, c"opaque", opaque),
                (get_d3d12, c"twelve", d3d12),
                (get_d3d11, c"eleven", d3d11),
                (get_d3d12, c"opaque", opaque),
                (get_d3d11, c"opaque", opaque),
            ] {
                let mut out = std::ptr::null_mut();
                assert_eq!(get(this, name.as_ptr(), &mut out), 0x1);
                assert_eq!(out, expected);
            }
            let mut out = opaque;
            assert_eq!(get_d3d12(this, c"eleven".as_ptr(), &mut out), NGX_FAIL);
            assert_eq!(get_d3d11(this, c"twelve".as_ptr(), &mut out), NGX_FAIL);
            assert_eq!(out, opaque, "wrong resource kinds must not write the out pointer");
        }

        // SAFETY: a live map and NUL-terminated name.
        unsafe { (VTABLE.set_u32)(this, c"number".as_ptr(), 1) };
        let mut number_for_pointer: *mut c_void = std::ptr::dangling_mut();
        let mut pointer_for_number = 1u32;
        // SAFETY: as above.
        unsafe {
            assert!(!succeeded((VTABLE.get_d3d12)(this, c"number".as_ptr(), &mut number_for_pointer)));
            assert!(!succeeded((VTABLE.get_u32)(this, c"twelve".as_ptr(), &mut pointer_for_number)));
        }
        assert_eq!(number_for_pointer, std::ptr::dangling_mut());
        assert_eq!(pointer_for_number, 1);
    }

    #[test]
    fn reset_empties_the_map() {
        let object = Object::new();
        let this = object.raw();
        // SAFETY: a live map and a NUL-terminated name.
        unsafe { (VTABLE.set_u32)(this, c"count".as_ptr(), 7) };
        let mut count = 0u32;
        // SAFETY: as above.
        unsafe {
            assert_eq!((VTABLE.get_u32)(this, c"count".as_ptr(), &mut count), 0x1);
            (VTABLE.reset)(this);
        }
        assert_eq!(count, 7);
        // SAFETY: as above.
        let result = unsafe { (VTABLE.get_u32)(this, c"count".as_ptr(), &mut count) };
        assert!(!succeeded(result), "a reset map has no value under the name");
    }

    #[test]
    fn the_msvc_map_wraps_our_own_vtable() {
        let object = Object::new();
        // SAFETY: a live map of exactly this layout.
        let map = unsafe { Map::msvc(object.raw()) };
        map.set_u32(c"count", 4);
        map.set_f32(c"half", 1.5);
        assert_eq!(map.get_u32(c"count"), Some(4));
        assert_eq!(map.get_u32(c"half"), Some(1));
        map.reset();
        assert_eq!(map.get_u32(c"count"), None);
    }

    #[test]
    fn a_cap_of_none_zero_or_a_positive_count_is_clamped() {
        for (reported, cap) in [
            (None, 1),
            (Some(0), 1),
            (Some(1), 1),
            (Some(2), 2),
            (Some(3), 3),
            (Some(5), 5),
            (Some(6), 5),
            (Some(u32::MAX), 5),
        ] {
            assert_eq!(self::cap(reported), cap, "{reported:?}");
        }
    }

    #[test]
    fn a_map_without_a_reported_cap_gives_one() {
        let object = Object::new();
        let this = object.raw();
        // SAFETY: a live map.
        let map = unsafe { Map::msvc(this) };
        assert_eq!(map.get_u32(c"DLSSG.MultiFrameCountMax"), None);
        assert_eq!(cap(map.get_u32(c"DLSSG.MultiFrameCountMax")), 1);
        set_number(this, c"DLSSG.MultiFrameCountMax", 7.0);
        assert_eq!(cap(map.get_u32(c"DLSSG.MultiFrameCountMax")), 5);
    }

    /// A folder of this test's own, holding no provider.
    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("larp-anr-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("a scratch folder");
        dir
    }

    #[test]
    fn a_missing_provider_names_the_fixed_path_and_how_to_install_it() {
        let dir = scratch("missing");
        let why = provider_path_beside(&dir).expect_err("no provider there");
        assert!(
            why.contains("install Apex ANR FG as anr\\dlssg\\anr_fg.dll beside larp.exe"),
            "{why}"
        );
        assert!(why.contains("anr_fg.dll"), "{why}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_fixed_provider_location_is_the_only_one_read() {
        let dir = scratch("present");
        let anr = dir.join("anr").join("dlssg");
        std::fs::create_dir_all(&anr).expect("the provider's folder");
        let dll = anr.join("anr_fg.dll");
        std::fs::write(&dll, b"not a PE").expect("a placeholder file");
        assert_eq!(provider_path_beside(&dir).expect("the fixed path"), dll);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_non_pe_provider_file_does_not_load() {
        let dir = scratch("non-pe");
        let dll = dir.join("anr_fg.dll");
        std::fs::write(&dll, b"this is not a PE image").expect("a text file");
        let why = load_module(&dll).expect_err("a text file is not a DLL");
        assert!(why.contains("did not load"), "{why}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_unsigned_provider_file_is_refused_before_loading() {
        let dir = scratch("unsigned");
        let dll = dir.join("anr_fg.dll");
        std::fs::write(&dll, b"this file carries no Authenticode signature").expect("a text file");
        let why = verify_signature(&dll).expect_err("no signature");
        assert!(why.contains("is not validly signed"), "{why}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
