//! Loading Intel's XeSS Frame Generation pair, after checking the exact
//! bytes of both files and refusing anything already loaded.
//!
//! The verified files stay open without write or delete sharing through both
//! loads. Refuse local redirection before loading; request both DLLs by
//! absolute path with `LOAD_LIBRARY_SEARCH_SYSTEM32`, and check the returned
//! module paths before looking up exports.
//!
//! This does not isolate the Windows loader or the Wine prefix. A post-load
//! check cannot undo DLL initialization. It catches unexpected mappings but
//! does not protect against concurrent loader/filesystem changes, arbitrary
//! in-process code, or a compromised OS or dependency.

use std::ffi::{OsStr, OsString, c_void};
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
    GetModuleFileNameW, GetModuleHandleW, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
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
const VC_RUNTIME: [&str; 3] = ["vcruntime140.dll", "vcruntime140_1.dll", "msvcp140.dll"];

/// One loaded module, owning a `LoadLibraryExW` reference.
pub(crate) struct Module(usize);

impl Module {
    pub(crate) fn handle(&self) -> *mut c_void {
        self.0 as _
    }
}

impl Drop for Module {
    fn drop(&mut self) {
        // SAFETY: this owns one LoadLibraryExW reference.
        unsafe { windows_sys::Win32::Foundation::FreeLibrary(self.0 as _) };
    }
}

/// The pinned pair beside `exe`, verified together and loaded with XeLL first.
pub(crate) fn load_pair(exe: &Path) -> Result<(Module, Module), String> {
    load_pair_with(exe, &XELL, &FG, |path| {
        if path.file_name() == Some(OsStr::new(XELL.name)) {
            check_vc_runtime()?;
        }
        load_module(path)
    })
}

fn load_pair_with<M>(
    exe: &Path,
    xell: &RuntimeFile,
    fg: &RuntimeFile,
    mut load: impl FnMut(&Path) -> Result<(M, PathBuf), String>,
) -> Result<(M, M), String> {
    let exe = std::path::absolute(exe)
        .map_err(|error| format!("could not resolve {}: {error}", exe.display()))?;
    let (Some(exe_dir), Some(exe_name)) = (exe.parent(), exe.file_name()) else {
        return Err("could not find the LARP executable directory".to_owned());
    };
    let dir = exe_dir.join("xess");
    for name in [OsStr::new(xell.name), OsStr::new(fg.name)] {
        if let Some(reason) = redirection_blocker(&dir, name).or_else(|| redirection_blocker(exe_dir, name)) {
            return Err(reason);
        }
    }
    if let Some(reason) = redirection_blocker(exe_dir, exe_name).or_else(|| {
        if exe_name == "larp.exe" { None } else { redirection_blocker(exe_dir, OsStr::new("larp.exe")) }
    }) {
        return Err(reason);
    }
    let xell_path = dir.join(xell.name);
    let fg_path = dir.join(fg.name);
    let xell_file = verify_runtime(&xell_path, xell.length, xell.sha256)?;
    let fg_file = verify_runtime(&fg_path, fg.length, fg.sha256)?;
    // Check the loader's initial state close to the loads.
    for file in [xell, fg] {
        if !loaded_module(file.name).is_null() {
            return Err(format!(
                "{} was already loaded into this process; remove the other copy and restart",
                file.name
            ));
        }
    }
    let mut load_verified = |path: &Path| {
        let (module, mapped_path) = load(path)?;
        check_module_path(path, &mapped_path)?;
        Ok::<_, String>(module)
    };
    let xell_module = load_verified(&xell_path)?;
    let fg_module = load_verified(&fg_path)?;
    drop((xell_file, fg_file));
    Ok((xell_module, fg_module))
}

fn redirection_blocker(dir: &Path, name: &OsStr) -> Option<String> {
    let mut local = name.to_os_string();
    local.push(".local");
    let path = dir.join(local);
    match std::fs::symlink_metadata(&path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => Some(format!(
            "could not rule out DLL redirection at {}: {error}; remove any artifact there and restart",
            path.display()
        )),
        Ok(_) => Some(format!("DLL redirection at {}; remove it and restart", path.display())),
    }
}

/// Opens `path` read-only and returns it only when its exact length and
/// SHA-256 are those pinned here. Keep the handle open while loading by path.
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

fn loaded_module(name: &str) -> HMODULE {
    // SAFETY: a NUL-terminated module name; the returned handle is not owned.
    unsafe { GetModuleHandleW(wide(name).as_ptr()) }
}

/// Loads one verified file by absolute path, searching only System32 for
/// dependencies that are not already in the process.
fn load_module(path: &Path) -> Result<(Module, PathBuf), String> {
    use std::os::windows::ffi::OsStrExt;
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
    let owned = Module(module as usize);
    let mapped_path = module_path(module)?;
    Ok((owned, mapped_path))
}

fn module_path(module: HMODULE) -> Result<PathBuf, String> {
    use std::os::windows::ffi::OsStringExt;
    let mut buffer = vec![0u16; 260];
    loop {
        // SAFETY: a live module and a writable buffer of the length given.
        let length = unsafe { GetModuleFileNameW(module, buffer.as_mut_ptr(), buffer.len() as u32) } as usize;
        if length == 0 {
            return Err(format!("could not identify a loaded DLL: {}; restart after checking the runtime", std::io::Error::last_os_error()));
        }
        if length < buffer.len() {
            return Ok(OsString::from_wide(&buffer[..length]).into());
        }
        buffer.resize(buffer.len() * 2, 0);
    }
}

fn check_module_path(expected: &Path, mapped: &Path) -> Result<(), String> {
    if mapped == expected {
        return Ok(());
    }
    Err(format!(
        "the loader mapped {} instead of {}; remove the other copy and restart",
        mapped.display(), expected.display()
    ))
}

fn check_vc_runtime() -> Result<(), String> {
    use std::os::windows::ffi::OsStringExt;
    let mut buffer = vec![0u16; 260];
    loop {
        // SAFETY: a writable buffer of the length given.
        let length = unsafe { GetSystemDirectoryW(buffer.as_mut_ptr(), buffer.len() as u32) } as usize;
        if length == 0 {
            return Err(format!("could not find the system folder: {}", std::io::Error::last_os_error()));
        }
        if length < buffer.len() {
            let dir = PathBuf::from(OsString::from_wide(&buffer[..length]));
            for name in VC_RUNTIME {
                let expected = dir.join(name);
                if !expected.is_file() {
                    return Err(format!(
                        "{} is missing; install the Microsoft Visual C++ 2015-2022 x64 runtime and restart",
                        expected.display()
                    ));
                }
                let module = loaded_module(name);
                if !module.is_null() {
                    // System32-only search does not stop reuse of a dependency
                    // already loaded elsewhere. Do not accept those copies.
                    let mapped = module_path(module)?;
                    if mapped != expected && !std::fs::canonicalize(&mapped).ok().zip(std::fs::canonicalize(&expected).ok())
                        .is_some_and(|(mapped, expected)| mapped == expected)
                    {
                        check_module_path(&expected, &mapped)?;
                    }
                }
            }
            return Ok(());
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
        let root = scratch("verify");
        let exe = root.join("larp.exe");
        let dir = root.join("xess");
        fs::create_dir(&dir).unwrap();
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
        let result = load_pair_with(&exe, &xell, &fg, |path| {
            loads.set(loads.get() + 1);
            Ok(((), path.to_path_buf()))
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
        load_pair_with(&exe, &xell, &fg, |path| {
            order.borrow_mut().push(path.file_name().unwrap().to_string_lossy().into_owned());
            Ok(((), path.to_path_buf()))
        })
        .unwrap();
        assert_eq!(*order.borrow(), [XELL.name, FG.name]);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn xefg_redirection_artifacts_block_both_loads() {
        let root = scratch("redirection");
        let exe = root.join("larp.exe");
        let dir = root.join("xess");
        fs::create_dir(&dir).unwrap();
        let xell = fixture(&XELL);
        let fg = fixture(&FG);
        fs::write(dir.join(xell.name), FIXTURE).unwrap();
        fs::write(dir.join(fg.name), FIXTURE).unwrap();
        for (parent, artifact) in [
            (&dir, "libxess_fg.dll.local"),
            (&root, "libxell.dll.local"),
            (&root, "larp.exe.local"),
        ] {
            fs::create_dir(parent.join(artifact)).unwrap();
            let result: Result<((), ()), _> = load_pair_with(&exe, &xell, &fg, |path| {
                panic!("{} must not be loaded with {artifact} present", path.display())
            });
            let error = result.err().expect("redirection must be refused");
            assert!(error.contains(artifact) && error.contains("restart"), "{error}");
            fs::remove_dir(parent.join(artifact)).unwrap();
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn xefg_refuses_a_loaded_module_from_a_different_path() {
        let root = scratch("mapped");
        let exe = root.join("larp.exe");
        let dir = root.join("xess");
        fs::create_dir(&dir).unwrap();
        let xell = fixture(&XELL);
        let fg = fixture(&FG);
        fs::write(dir.join(xell.name), FIXTURE).unwrap();
        fs::write(dir.join(fg.name), FIXTURE).unwrap();
        struct Mapping<'a>(&'a Cell<u32>);
        impl Drop for Mapping<'_> {
            fn drop(&mut self) {
                self.0.set(self.0.get() + 1);
            }
        }
        let unmapped = Cell::new(0);
        let result = load_pair_with(&exe, &xell, &fg, |path| {
            assert_eq!(path, dir.join(xell.name), "a mismatch must stop before FG loads");
            Ok((Mapping(&unmapped), root.join(xell.name)))
        });
        let error = result.err().expect("the loaded path did not match");
        assert!(error.contains(&root.join(xell.name).display().to_string()), "{error}");
        assert_eq!(unmapped.get(), 1);
        fs::remove_dir_all(root).unwrap();
    }
}
