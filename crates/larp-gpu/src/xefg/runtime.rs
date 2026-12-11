//! Loading Intel's XeSS Frame Generation pair, after checking the exact
//! bytes of both files and refusing anything already loaded.
//!
//! The SDK's own guide asks for `libxell.dll` and `libxess_fg.dll` beside
//! the executable. A signature is not enough here: a modified file still
//! verifies against a certificate that was never checked, and one swapped
//! after validation would load something else. So both files are held open
//! while their size and SHA-256 are checked, and only then loaded by absolute
//! path with `LOAD_LIBRARY_SEARCH_SYSTEM32`.

use std::ffi::c_void;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::HMODULE;
use windows_sys::Win32::Security::Cryptography::{
    BCRYPT_ALG_HANDLE, BCRYPT_HASH_HANDLE, BCRYPT_OBJECT_LENGTH, BCRYPT_SHA256_ALGORITHM,
    BCryptCloseAlgorithmProvider, BCryptCreateHash, BCryptDestroyHash, BCryptFinishHash,
    BCryptGetProperty, BCryptHashData, BCryptOpenAlgorithmProvider,
};
use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;
use windows_sys::Win32::System::LibraryLoader::{
    GetModuleHandleW, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;

/// One pinned file of Intel's XeSS SDK 3.0.2 runtime, from the official ZIP
/// (SHA-256 `88b8a373f30e33f3558a77a93e634f11b8132fc3047ea1a8edeead32b8471990`).
pub(crate) struct RuntimeFile {
    pub(crate) name: &'static str,
    pub(crate) length: u64,
    pub(crate) sha256: [u8; 32],
}

pub(crate) const XELL: RuntimeFile = RuntimeFile {
    name: "libxell.dll",
    length: 415368,
    sha256: [
        0xd2, 0x03, 0x0d, 0xcd, 0x69, 0x4f, 0xda, 0x8f, 0x2e, 0xc7, 0xe0, 0x44, 0xb1, 0x3e, 0x6d, 0xb8,
        0xf0, 0xb5, 0x6d, 0x4b, 0xa9, 0x11, 0x3a, 0x5e, 0xfa, 0xd3, 0x34, 0xe3, 0xf3, 0xde, 0xd8, 0xc7,
    ],
};

pub(crate) const FG: RuntimeFile = RuntimeFile {
    name: "libxess_fg.dll",
    length: 22957432,
    sha256: [
        0xec, 0x5e, 0x0c, 0x65, 0xe0, 0x75, 0x57, 0x0c, 0x6e, 0xde, 0x72, 0x61, 0x8b, 0xb6, 0x66, 0xd0,
        0xbe, 0x0c, 0x2e, 0x10, 0xb2, 0xea, 0x97, 0x62, 0xc0, 0xfe, 0x8c, 0xb8, 0xe3, 0x75, 0xab, 0x27,
    ],
};

/// The bytes read per `BCryptHashData` call: bounded so a multi-megabyte DLL
/// never sits in memory here.
const CHUNK: usize = 1 << 20;

/// The Visual C++ runtime `libxess_fg.dll` imports. The Intel SDK requires
/// it in the prefix/System32; it is never looked for beside the title.
const VC_RUNTIME: [&str; 2] = ["vcruntime140.dll", "msvcp140.dll"];

/// One loaded module, owning a `LoadLibraryExW` reference.
pub(crate) struct Module(usize);

impl Module {
    pub(crate) fn handle(&self) -> *mut c_void {
        self.0 as _
    }
}

impl Drop for Module {
    fn drop(&mut self) {
        if self.0 == 0 {
            return;
        }
        // SAFETY: this owns one LoadLibraryExW reference.
        unsafe { windows_sys::Win32::Foundation::FreeLibrary(self.0 as _) };
    }
}

/// The pinned pair under `dir`, both verified before either loads, then
/// loaded with XeLL first. `load` is the one OS step, so a test can prove
/// nothing loads until both files check out.
pub(crate) fn load_pair(
    dir: &Path,
    load: impl FnMut(&Path) -> Result<Module, String>,
) -> Result<(Module, Module), String> {
    load_pair_with(dir, &XELL, &FG, load)
}

/// [`load_pair`] for the two files it is given; production always passes the
/// pinned pair, while a test can substitute fixtures that are actually written.
fn load_pair_with(
    dir: &Path,
    xell: &RuntimeFile,
    fg: &RuntimeFile,
    mut load: impl FnMut(&Path) -> Result<Module, String>,
) -> Result<(Module, Module), String> {
    if let Some(name) = preloaded([xell, fg]) {
        return Err(format!(
            "{name} was already loaded into this process, so it was not the verified file; \
             remove the other copy and restart"
        ));
    }
    let dir = std::path::absolute(dir)
        .map_err(|error| format!("could not resolve {}: {error}", dir.display()))?;
    let xell_path = dir.join(xell.name);
    let fg_path = dir.join(fg.name);
    // Both handles stay open until both libraries have loaded: a file
    // replaced on disk meanwhile cannot be the one this process runs.
    let xell_file = verify_runtime(&xell_path, xell.length, xell.sha256)?;
    let fg_file = verify_runtime(&fg_path, fg.length, fg.sha256)?;
    let xell_module = load(&xell_path)?;
    let fg_module = load(&fg_path)?;
    drop((xell_file, fg_file));
    Ok((xell_module, fg_module))
}

/// Opens `path` read-only and returns it only when its exact length and
/// SHA-256 are those pinned here. The open handle is what gets loaded, so the
/// bytes checked are the bytes loaded.
pub(crate) fn verify_runtime(path: &Path, length: u64, sha256: [u8; 32]) -> Result<File, String> {
    use std::os::windows::fs::OpenOptionsExt;
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .open(path)
        .map_err(|error| {
            format!(
                "could not open {}: {error}; copy Intel's XeSS 3.0.2 libxell.dll and \
                 libxess_fg.dll into the xess folder beside larp.exe",
                path.display()
            )
        })?;
    let actual = file
        .metadata()
        .map_err(|error| format!("could not read {}: {error}", path.display()))?
        .len();
    if actual != length {
        return Err(format!(
            "{} is {actual} bytes; this LARP expects the XeSS 3.0.2 file of {length} bytes",
            path.display()
        ));
    }
    let digest = sha256_of(&mut file).map_err(|error| format!("could not check {}: {error}", path.display()))?;
    if digest != sha256 {
        return Err(format!(
            "{} did not match the official Intel XeSS 3.0.2 file (modified or another version); \
             reinstall the runtime",
            path.display()
        ));
    }
    Ok(file)
}

fn wide(name: &str) -> Vec<u16> {
    name.encode_utf16().chain([0]).collect()
}

/// One of the pair's names already in this process: its code and
/// configuration were not checked by this path, so no proxy is made.
fn preloaded(files: [&RuntimeFile; 2]) -> Option<&'static str> {
    for file in files {
        let name = wide(file.name);
        // SAFETY: a NUL-terminated module name; the returned handle is not ours.
        let module: HMODULE = unsafe { GetModuleHandleW(name.as_ptr()) };
        if !module.is_null() {
            return Some(file.name);
        }
    }
    None
}

/// Loads one verified file by absolute path. Only the system folder is
/// searched for its imports (the VC++ runtime); the title's folder, the
/// working directory, Wine overrides and the global path are never used.
pub(crate) fn load_module(path: &Path) -> Result<Module, String> {
    use std::os::windows::ffi::OsStrExt;
    if let Some(missing) = missing_vc_runtime() {
        return Err(format!(
            "{} needs the Microsoft Visual C++ 2015-2022 x64 runtime; {missing} is not in the \
             system folder — install it and restart",
            path.display()
        ));
    }
    let name: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    // SAFETY: an absolute, NUL-terminated path and a documented flag set.
    let module = unsafe { LoadLibraryExW(name.as_ptr(), null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32) };
    if module.is_null() {
        return Err(format!(
            "{} did not load ({}); its Visual C++ runtime or one of its DLLs is missing",
            path.display(),
            std::io::Error::last_os_error()
        ));
    }
    Ok(Module(module as usize))
}

fn missing_vc_runtime() -> Option<&'static str> {
    let mut buffer = vec![0u16; 260];
    loop {
        // SAFETY: a writable buffer of the length given.
        let length = unsafe { GetSystemDirectoryW(buffer.as_mut_ptr(), buffer.len() as u32) } as usize;
        if length == 0 {
            return Some(VC_RUNTIME[0]);
        }
        if length < buffer.len() {
            let dir = PathBuf::from(String::from_utf16_lossy(&buffer[..length]));
            return VC_RUNTIME.into_iter().find(|name| !dir.join(name).is_file());
        }
        buffer.resize(length + 1, 0);
    }
}

/// Streaming SHA-256 of an open file, with every BCrypt handle released even
/// when a step fails.
fn sha256_of(file: &mut File) -> Result<[u8; 32], String> {
    let mut algorithm: BCRYPT_ALG_HANDLE = null_mut();
    status(unsafe {
        BCryptOpenAlgorithmProvider(&mut algorithm, BCRYPT_SHA256_ALGORITHM, null(), 0)
    })?;
    let algorithm = Algorithm(algorithm);
    let mut object_length = 0u32;
    let mut written = 0u32;
    status(unsafe {
        BCryptGetProperty(
            algorithm.0,
            BCRYPT_OBJECT_LENGTH,
            (&raw mut object_length).cast(),
            size_of::<u32>() as u32,
            &mut written,
            0,
        )
    })?;
    let mut object = vec![0u8; object_length as usize];
    let mut hash: BCRYPT_HASH_HANDLE = null_mut();
    status(unsafe {
        BCryptCreateHash(
            algorithm.0,
            &mut hash,
            object.as_mut_ptr(),
            object_length,
            null(),
            0,
            0,
        )
    })?;
    let hash = Hash(hash);
    let mut chunk = vec![0u8; CHUNK];
    loop {
        let read = file.read(&mut chunk).map_err(|error| error.to_string())?;
        if read == 0 {
            break;
        }
        status(unsafe { BCryptHashData(hash.0, chunk.as_ptr(), read as u32, 0) })?;
    }
    let mut digest = [0u8; 32];
    status(unsafe { BCryptFinishHash(hash.0, digest.as_mut_ptr(), digest.len() as u32, 0) })?;
    Ok(digest)
}

fn status(code: i32) -> Result<(), String> {
    if code >= 0 {
        Ok(())
    } else {
        Err(format!("SHA-256 failed (NTSTATUS 0x{code:08X})"))
    }
}

struct Algorithm(BCRYPT_ALG_HANDLE);

impl Drop for Algorithm {
    fn drop(&mut self) {
        // SAFETY: this owns one opened algorithm provider.
        unsafe { BCryptCloseAlgorithmProvider(self.0, 0) };
    }
}

struct Hash(BCRYPT_HASH_HANDLE);

impl Drop for Hash {
    fn drop(&mut self) {
        // SAFETY: this owns one created hash.
        unsafe { BCryptDestroyHash(self.0) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::fs;
    use std::path::PathBuf;

    // Chosen by the test, not by the code under test: `sha256sum` of
    // `b"larp xess runtime fixture v1"`.
    const FIXTURE: &[u8] = b"larp xess runtime fixture v1";
    const FIXTURE_SHA256: [u8; 32] = [
        0x5a, 0x66, 0xdc, 0xd5, 0x51, 0x38, 0xa2, 0x0c, 0x0b, 0x14, 0x2c, 0x6e, 0x5c, 0xdc, 0xd0, 0xe5,
        0xf0, 0x3a, 0xf6, 0x00, 0x89, 0x14, 0x28, 0x99, 0x60, 0xf9, 0x94, 0x48, 0x25, 0xb2, 0xc4, 0x71,
    ];

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("larp-xefg-runtime-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A spec for the pinned name, but with the fixture's size and digest, so
    /// the two written files can actually be verified and loaded.
    fn fixture(file: &RuntimeFile) -> RuntimeFile {
        RuntimeFile {
            name: file.name,
            length: FIXTURE.len() as u64,
            sha256: FIXTURE_SHA256,
        }
    }

    #[test]
    fn xefg_refuses_modified_or_incomplete_runtime() {
        let dir = scratch("verify");
        let xell = fixture(&XELL);
        let fg = fixture(&FG);
        let missing = dir.join(XELL.name);
        let error = verify_runtime(&missing, XELL.length, XELL.sha256).unwrap_err();
        assert!(error.contains("libxell.dll"), "{error}");

        let good = dir.join("good.dll");
        fs::write(&good, FIXTURE).unwrap();
        assert!(verify_runtime(&good, FIXTURE.len() as u64, FIXTURE_SHA256).is_ok());

        // The exact size is required, and the error names both numbers.
        let error = verify_runtime(&good, FIXTURE.len() as u64 + 1, FIXTURE_SHA256).unwrap_err();
        assert!(
            error.contains(&FIXTURE.len().to_string()) && error.contains(&(FIXTURE.len() + 1).to_string()),
            "{error}"
        );

        // Same size, one byte changed: the digest refuses it.
        let mut bytes = FIXTURE.to_vec();
        bytes[0] ^= 0x20;
        let mutated = dir.join("mutated.dll");
        fs::write(&mutated, &bytes).unwrap();
        let error = verify_runtime(&mutated, FIXTURE.len() as u64, FIXTURE_SHA256).unwrap_err();
        assert!(error.contains("modified") || error.contains("did not match"), "{error}");

        // Both files are checked before either module is loaded: XeLL checks
        // out here, and the mutated second file names itself before any load.
        fs::write(dir.join(XELL.name), FIXTURE).unwrap();
        fs::write(dir.join(FG.name), &bytes).unwrap();
        let loads = Cell::new(0);
        let result = load_pair_with(&dir, &xell, &fg, |_| {
            loads.set(loads.get() + 1);
            Ok(Module(0))
        });
        let error = match result {
            Ok(_) => panic!("a mutated second runtime file must not load"),
            Err(error) => error,
        };
        assert!(error.contains(FG.name), "{error}");
        assert_eq!(loads.get(), 0, "no module may load before both files check out");

        // A verified fixture pair loads XeLL before the frame generation library.
        fs::write(dir.join(FG.name), FIXTURE).unwrap();
        let order = RefCell::new(Vec::new());
        let (xell_module, fg_module) = load_pair_with(&dir, &xell, &fg, |path| {
            order.borrow_mut().push(path.file_name().unwrap().to_string_lossy().into_owned());
            Ok(Module(0))
        })
        .unwrap();
        assert_eq!(*order.borrow(), [XELL.name, FG.name]);
        drop((xell_module, fg_module));
        let _ = fs::remove_dir_all(&dir);
    }
}
