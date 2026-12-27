//! Discord client compatibility helpers.
//!
//! `executable_fingerprint` is a 146-byte structure that Discord's desktop
//! client signs for `PLAY_ON_DESKTOP` quest heartbeats. The layout and the
//! XOR stream are re-implemented here so the REST API accepts heartbeats sent
//! by this app without a running game. The format follows the public
//! reverse-engineering notes from the discord-quest-helper project (MIT).

use anyhow::{bail, Context, Result};
use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

const FINGERPRINT_LEN: usize = 0x92;
const FINGERPRINT_SALT: &str = "https://discord.com/careers";
/// Discord reads at most this much of an executable (headers plus section table).
const HEADER_READ_LIMIT: usize = 0x1_0000;

fn sha256(data: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hasher.finalize().into()
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

fn hardware_prefix() -> &'static str {
    static PREFIX: OnceLock<String> = OnceLock::new();
    PREFIX.get_or_init(|| {
        let cores = std::thread::available_parallelism()
            .map(|value| value.get())
            .unwrap_or(8);
        format!("hw:{}:{}:{}:", host_os_tag(), std::env::consts::ARCH, cores)
    })
}

fn renderer_hardware_token() -> &'static str {
    static TOKEN: OnceLock<String> = OnceLock::new();
    TOKEN.get_or_init(|| {
        hex(&sha256(
            format!("dqh-renderer-hw-v1:{}", hardware_prefix()).as_bytes(),
        ))
    })
}

fn hardware_sha256(user_id: &str) -> [u8; 32] {
    sha256(format!("{}:{user_id}", renderer_hardware_token()).as_bytes())
}

/// Mirror Discord's `Module 973522` executable path normalisation: lowercase,
/// forward slashes, and only the last two path segments.
pub fn format_executable_path(path: &str) -> String {
    let normalized = path.trim().to_lowercase().replace('\\', "/");
    let parts: Vec<&str> = normalized
        .split('/')
        .filter(|part| !part.is_empty())
        .collect();
    if parts.len() >= 2 {
        format!("{}/{}", parts[parts.len() - 2], parts[parts.len() - 1])
    } else {
        parts.first().copied().unwrap_or_default().to_string()
    }
}

/// The fields Discord copies out of a real executable before signing them.
struct Parts {
    file_size: u64,
    time_date_stamp: u32,
    size_of_image: u32,
    headers: [u8; 32],
    machine: [u8; 32],
    sections: [u8; 32],
    certificate: [u8; 32],
    flags: u8,
}

impl Parts {
    /// Packs and obfuscates the struct the way `sub_1350` does.
    fn finish(self, user_id: &str) -> String {
        let mut plain = [0u8; FINGERPRINT_LEN];
        plain[0x00] = 0x01;
        plain[0x01] = self.flags;
        plain[0x02..0x0A].copy_from_slice(&self.file_size.to_le_bytes());
        plain[0x0A..0x0E].copy_from_slice(&self.time_date_stamp.to_le_bytes());
        plain[0x0E..0x12].copy_from_slice(&self.size_of_image.to_le_bytes());
        plain[0x12..0x32].copy_from_slice(&self.headers);
        plain[0x32..0x52].copy_from_slice(&self.machine);
        plain[0x52..0x72].copy_from_slice(&self.sections);
        plain[0x72..0x92].copy_from_slice(&self.certificate);

        let xor_key = sha256(format!("{user_id}{FINGERPRINT_SALT}").as_bytes());
        let mut cipher = [0u8; FINGERPRINT_LEN];
        cipher[0] = plain[0];
        for index in 1..FINGERPRINT_LEN {
            cipher[index] = plain[index] ^ xor_key[(index - 1) & 31];
        }

        BASE64.encode(cipher)
    }
}

/// Build the 196-character Base64 fingerprint Discord expects in a
/// `PLAY_ON_DESKTOP` heartbeat.
pub fn synthesize_fingerprint(
    user_id: &str,
    app_id: &str,
    exe_path: &str,
    is_pe64: bool,
) -> String {
    let normalized_path = format_executable_path(exe_path);
    let seed = format!("{app_id}:{normalized_path}");
    let seed_hash = sha256(format!("seed:{seed}").as_bytes());

    let base_mb =
        20u64 + (u32::from_le_bytes(seed_hash[0..4].try_into().unwrap_or([0; 4])) as u64 % 120);
    let extra_bytes =
        (u32::from_le_bytes(seed_hash[4..8].try_into().unwrap_or([0; 4])) as u64 % 1024) * 512;
    let file_size = base_mb * 1024 * 1024 + extra_bytes;

    let time_date_stamp = 1_704_067_200u32.wrapping_add(
        u32::from_le_bytes(seed_hash[8..12].try_into().unwrap_or([0; 4])) % 55_000_000,
    );
    let pages = 0x3800u32
        + (u16::from_le_bytes(seed_hash[12..14].try_into().unwrap_or([0; 2])) as u32 % 0x4000);
    let size_of_image = pages.wrapping_mul(0x1000);

    Parts {
        file_size,
        time_date_stamp,
        size_of_image,
        headers: sha256(
            format!("PE_HEADERS_V1:{seed}:{time_date_stamp}:{size_of_image}").as_bytes(),
        ),
        machine: hardware_sha256(user_id),
        sections: sha256(format!("PE_SECTIONS_V1:{seed}:{size_of_image}").as_bytes()),
        certificate: sha256(format!("AUTHENTICODE_CERT_V1:{seed}").as_bytes()),
        flags: if is_pe64 { 0x03 } else { 0x01 },
    }
    .finish(user_id)
}

pub fn host_os_tag() -> &'static str {
    if cfg!(windows) {
        "win32"
    } else if cfg!(target_os = "macos") {
        "darwin"
    } else {
        "linux"
    }
}

fn sanitize_app_name(name: &str) -> String {
    name.chars()
        .map(|ch| match ch {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => ' ',
            other => other,
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn app_slug(name: &str) -> String {
    name.to_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join("-")
}

fn normalize_exe(name: &str) -> String {
    let file = name
        .trim()
        .trim_start_matches('>')
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(name)
        .trim();
    if cfg!(windows) {
        file.to_string()
    } else {
        file.strip_suffix(".exe")
            .or_else(|| file.strip_suffix(".EXE"))
            .unwrap_or(file)
            .to_string()
    }
}

/// Resolve a plausible executable path and PE bitness from `/applications/public`
/// metadata `(os, name)` pairs.
pub fn resolve_executable(
    app_name: &str,
    executables: &[(String, String)],
) -> Option<(String, bool)> {
    let app = sanitize_app_name(app_name);
    let default_exe = if cfg!(windows) {
        format!("{app}.exe")
    } else {
        app.clone()
    };

    let priorities: &[&str] = if cfg!(windows) {
        &["win32"]
    } else if cfg!(target_os = "macos") {
        &["darwin", "win32"]
    } else {
        &["linux", "win32"]
    };

    let selected = priorities.iter().find_map(|os| {
        executables
            .iter()
            .find(|(entry_os, entry_name)| entry_os == *os && !entry_name.trim().is_empty())
    });

    let (raw_name, is_pe64) = match selected {
        Some((os, name)) => {
            let looks_like_pe = os == "win32" || name.trim().to_ascii_lowercase().ends_with(".exe");
            (name.as_str(), looks_like_pe)
        }
        None => (default_exe.as_str(), cfg!(windows)),
    };

    let exe = normalize_exe(raw_name);
    let path = if cfg!(windows) {
        format!(r"C:\Program Files\{app}\{exe}")
    } else if cfg!(target_os = "macos") {
        format!("/Applications/{app}.app/Contents/MacOS/{exe}")
    } else {
        format!("/opt/{}/{exe}", app_slug(&app))
    };

    if path.trim().is_empty() {
        None
    } else {
        Some((path, is_pe64))
    }
}

struct PeHeader {
    file_size: u64,
    time_date_stamp: u32,
    size_of_image: u32,
    headers: [u8; 32],
    sections: [u8; 32],
}

fn le_u16(buf: &[u8], offset: usize) -> Result<u16> {
    let slice = buf
        .get(offset..offset + 2)
        .context("The executable header is truncated")?;
    Ok(u16::from_le_bytes([slice[0], slice[1]]))
}

fn le_u32(buf: &[u8], offset: usize) -> Result<u32> {
    let slice = buf
        .get(offset..offset + 4)
        .context("The executable header is truncated")?;
    Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

/// Reads the PE32+ header fields the client fingerprints: the COFF timestamp,
/// `SizeOfImage`, and hashes of the headers and of the section table.
fn read_pe(path: &Path) -> Result<PeHeader> {
    let mut file =
        File::open(path).with_context(|| format!("Could not open {}", path.display()))?;
    let file_size = file
        .metadata()
        .with_context(|| format!("Could not stat {}", path.display()))?
        .len();
    let read_len = HEADER_READ_LIMIT.min(file_size as usize);
    let mut buf = vec![0u8; read_len];
    file.read_exact(&mut buf)
        .with_context(|| format!("Could not read {}", path.display()))?;
    drop(file);

    if le_u16(&buf, 0)? != 0x5A4D {
        bail!("{} is not an executable", path.display());
    }
    let pe = le_u32(&buf, 0x3C)? as usize;
    if le_u32(&buf, pe)? != 0x4550 {
        bail!("{} has no PE header", path.display());
    }

    let coff = pe + 4;
    let section_count = le_u16(&buf, coff + 2)? as usize;
    let time_date_stamp = le_u32(&buf, coff + 4)?;
    let optional_size = le_u16(&buf, coff + 16)? as usize;
    let optional = coff + 20;
    if le_u16(&buf, optional)? != 0x20B {
        bail!("{} is not a 64-bit executable", path.display());
    }
    let size_of_image = le_u32(&buf, optional + 56)?;

    let section_table = optional + optional_size;
    let section_end = section_table + section_count * 40;
    if section_end > buf.len() {
        bail!("{} has an unusual header layout", path.display());
    }

    Ok(PeHeader {
        file_size,
        time_date_stamp,
        size_of_image,
        headers: sha256(&buf[..section_table]),
        sections: sha256(&buf[section_table..section_end]),
    })
}

/// Build a real fingerprint from a signed executable, the way the desktop
/// client does: PE metadata, this machine's `MachineGuid` and the signer
/// certificate, bound to the account id.
#[cfg(windows)]
pub fn harvest(user_id: &str, path: &Path) -> Result<String> {
    let pe = read_pe(path)?;
    let guid = win::machine_guid().context("Could not read MachineGuid")?;
    let machine = sha256(format!("{guid}{user_id}").as_bytes());
    let certificate = win::signer_certificate_hash(path)
        .with_context(|| format!("{} has no readable signature", path.display()))?;
    Ok(Parts {
        file_size: pe.file_size,
        time_date_stamp: pe.time_date_stamp,
        size_of_image: pe.size_of_image,
        headers: pe.headers,
        machine,
        sections: pe.sections,
        certificate,
        flags: 0x03,
    }
    .finish(user_id))
}

#[cfg(not(windows))]
pub fn harvest(_user_id: &str, _path: &Path) -> Result<String> {
    bail!("Real fingerprints can only be harvested on Windows")
}

/// Game folders worth scanning, from the launchers installed on this machine.
#[cfg(windows)]
fn game_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();

    if let Some(steam) = win::read_string(
        win::HKEY_CURRENT_USER,
        "Software\\Valve\\Steam",
        "SteamPath",
    ) {
        let steam = PathBuf::from(steam.replace('/', "\\"));
        // Steam keeps extra libraries in this file; each line looks like
        // `"path"  "D:\\SteamLibrary"`.
        if let Ok(vdf) = std::fs::read_to_string(steam.join("steamapps/libraryfolders.vdf")) {
            for line in vdf.lines() {
                let Some(rest) = line.trim().strip_prefix("\"path\"") else {
                    continue;
                };
                if let Some(value) = rest.split('"').nth(1) {
                    roots.push(PathBuf::from(value.replace("\\\\", "\\")));
                }
            }
        }
        roots.push(steam);
    }

    for candidate in [
        r"C:\Program Files\Epic Games",
        r"C:\Program Files (x86)\Epic Games",
        r"C:\Program Files\Riot Games",
        r"C:\Riot Games",
        r"C:\GOG Games",
        r"C:\Program Files (x86)\GOG Galaxy\Games",
    ] {
        roots.push(PathBuf::from(candidate));
    }

    let mut seen = HashSet::new();
    roots
        .into_iter()
        .filter(|root| root.is_dir())
        .filter(|root| seen.insert(root.clone()))
        .map(|root| {
            let common = root.join("steamapps").join("common");
            if common.is_dir() {
                common
            } else {
                root
            }
        })
        .collect()
}

#[cfg(not(windows))]
fn game_roots() -> Vec<PathBuf> {
    Vec::new()
}

/// Every executable under the game folders, with catalog matches first and
/// installer/helper binaries last.
pub fn installed_game_exes(catalog_exes: &HashSet<String>) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for root in game_roots() {
        collect_exes(&root, 4, &mut found);
    }
    found.sort_by_key(|path| {
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        match (
            is_helper_binary(&name) || is_launcher_binary(&name),
            catalog_exes.contains(&name),
        ) {
            (true, _) => 3,
            (false, true) => 0,
            (false, false) => 1,
        }
    });
    found
}

/// Crash handlers, redistributables and uninstallers are signed too, but no
/// player ever launches them, so they make a poor fingerprint.
fn is_helper_binary(name: &str) -> bool {
    const MARKERS: [&str; 12] = [
        "crash",
        "unins",
        "setup",
        "redist",
        "install",
        "update",
        "helper",
        "diagnostic",
        "report",
        "cleanup",
        "easyanticheat",
        "battleye",
    ];
    MARKERS.iter().any(|marker| name.contains(marker))
}

fn is_launcher_binary(name: &str) -> bool {
    const MARKERS: [&str; 5] = ["launcher", "client", "portal", "bootstrap", "startup"];
    MARKERS.iter().any(|marker| name.contains(marker))
}

fn collect_exes(dir: &Path, depth: usize, found: &mut Vec<PathBuf>) {
    if depth == 0 || found.len() >= 20_000 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        let path = entry.path();
        if kind.is_dir() {
            collect_exes(&path, depth - 1, found);
        } else if path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
        {
            found.push(path);
        }
    }
}

#[cfg(windows)]
mod win {
    use anyhow::{Context, Result};
    use sha2::{Digest, Sha256};
    use std::ffi::{c_void, OsStr};
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;

    pub const HKEY_CURRENT_USER: usize = 0x8000_0001;
    const HKEY_LOCAL_MACHINE: usize = 0x8000_0002;
    const RRF_RT_REG_SZ: u32 = 0x0000_0002;

    type Handle = *mut c_void;

    #[link(name = "advapi32")]
    extern "system" {
        fn RegGetValueW(
            hive: usize,
            sub_key: *const u16,
            value: *const u16,
            flags: u32,
            kind: *mut u32,
            data: *mut c_void,
            size: *mut u32,
        ) -> i32;
    }

    fn wide(text: &str) -> Vec<u16> {
        OsStr::new(text).encode_wide().chain(Some(0)).collect()
    }

    /// Reads a `REG_SZ` value; `None` when the key or value is missing.
    pub fn read_string(hive: usize, sub_key: &str, value: &str) -> Option<String> {
        let sub_key = wide(sub_key);
        let value = wide(value);
        let mut buffer = vec![0u16; 1024];
        let mut size = (buffer.len() * 2) as u32;
        let status = unsafe {
            RegGetValueW(
                hive,
                sub_key.as_ptr(),
                value.as_ptr(),
                RRF_RT_REG_SZ,
                std::ptr::null_mut(),
                buffer.as_mut_ptr() as *mut c_void,
                &mut size,
            )
        };
        if status != 0 {
            return None;
        }
        let len = (size as usize / 2).saturating_sub(1).min(buffer.len());
        let text = String::from_utf16_lossy(&buffer[..len]);
        let text = text.trim().to_string();
        (!text.is_empty()).then_some(text)
    }

    pub fn machine_guid() -> Option<String> {
        read_string(
            HKEY_LOCAL_MACHINE,
            "SOFTWARE\\Microsoft\\Cryptography",
            "MachineGuid",
        )
    }

    // `CERT_*` structures, laid out exactly as crypt32 declares them.
    #[repr(C)]
    struct CryptDataBlob {
        cb_data: u32,
        pb_data: *mut u8,
    }

    #[repr(C)]
    struct CryptBitBlob {
        cb_data: u32,
        pb_data: *mut u8,
        unused_bits: u32,
    }

    #[repr(C)]
    struct CryptAlgId {
        obj_id: *mut i8,
        parameters: CryptDataBlob,
    }

    #[repr(C)]
    struct CryptPubKeyInfo {
        algorithm: CryptAlgId,
        public_key: CryptBitBlob,
    }

    #[repr(C)]
    struct FileTime {
        low: u32,
        high: u32,
    }

    #[repr(C)]
    #[allow(dead_code)]
    struct CertInfo {
        version: u32,
        serial_number: CryptDataBlob,
        signature_algorithm: CryptAlgId,
        issuer: CryptDataBlob,
        not_before: FileTime,
        not_after: FileTime,
        subject: CryptDataBlob,
        public_key_info: CryptPubKeyInfo,
        issuer_unique_id: CryptBitBlob,
        subject_unique_id: CryptBitBlob,
        extension_count: u32,
        extensions: *mut c_void,
    }

    #[repr(C)]
    #[allow(dead_code)]
    struct CertContext {
        encoding_type: u32,
        encoded: *mut u8,
        encoded_size: u32,
        info: *mut CertInfo,
        store: Handle,
    }

    const CERT_QUERY_OBJECT_FILE: u32 = 0x0000_0001;
    const CERT_QUERY_CONTENT_FLAG_PKCS7_SIGNED_EMBED: u32 = 0x0000_0400;
    const CERT_QUERY_FORMAT_FLAG_BINARY: u32 = 0x0000_0002;
    const CMSG_SIGNER_CERT_INFO_PARAM: u32 = 7;
    const CERT_FIND_SUBJECT_CERT: u32 = 11 << 16;
    const X509_ASN_ENCODING: u32 = 0x0000_0001;
    const PKCS_7_ASN_ENCODING: u32 = 0x0001_0000;
    const CALG_SHA_256: u32 = 0x0000_800C;
    const CERT_NAME_SIMPLE_DISPLAY_TYPE: u32 = 4;

    #[link(name = "crypt32")]
    extern "system" {
        fn CryptQueryObject(
            object_type: u32,
            object: *const c_void,
            content_flags: u32,
            format_flags: u32,
            flags: u32,
            message_encoding: *mut u32,
            content_type: *mut u32,
            format_type: *mut u32,
            store: *mut Handle,
            message: *mut Handle,
            context: *mut *const c_void,
        ) -> i32;
        fn CryptMsgGetParam(
            message: Handle,
            param_type: u32,
            index: u32,
            data: *mut c_void,
            size: *mut u32,
        ) -> i32;
        fn CryptMsgClose(message: Handle) -> i32;
        fn CertFindCertificateInStore(
            store: Handle,
            encoding: u32,
            find_flags: u32,
            find_type: u32,
            para: *const c_void,
            previous: *const CertContext,
        ) -> *const CertContext;
        fn CertFreeCertificateContext(context: *const CertContext) -> i32;
        fn CertCloseStore(store: Handle, flags: u32) -> i32;
        fn CertGetNameStringW(
            context: *const CertContext,
            name_type: u32,
            flags: u32,
            type_para: *mut c_void,
            name: *mut u16,
            name_len: u32,
        ) -> u32;
        fn CryptHashPublicKeyInfo(
            provider: *mut c_void,
            algorithm: u32,
            flags: u32,
            encoding: u32,
            info: *const CryptPubKeyInfo,
            hash: *mut u8,
            hash_len: *mut u32,
        ) -> i32;
    }

    /// `SHA-256(SimpleName || SPKI hash)` of the Authenticode signer, matching
    /// what the client stores in the fingerprint's certificate slot.
    pub fn signer_certificate_hash(path: &Path) -> Result<[u8; 32]> {
        let path: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        unsafe {
            let mut store: Handle = std::ptr::null_mut();
            let mut message: Handle = std::ptr::null_mut();
            let mut encoding = 0u32;
            let mut content = 0u32;
            let mut format = 0u32;
            let ok = CryptQueryObject(
                CERT_QUERY_OBJECT_FILE,
                path.as_ptr() as *const c_void,
                CERT_QUERY_CONTENT_FLAG_PKCS7_SIGNED_EMBED,
                CERT_QUERY_FORMAT_FLAG_BINARY,
                0,
                &mut encoding,
                &mut content,
                &mut format,
                &mut store,
                &mut message,
                std::ptr::null_mut(),
            );
            if ok == 0 || message.is_null() || store.is_null() {
                anyhow::bail!("no embedded signature");
            }

            let hash = signer_hash(message, store);
            CertCloseStore(store, 0);
            CryptMsgClose(message);
            hash.context("the signature has no usable signer certificate")
        }
    }

    unsafe fn signer_hash(message: Handle, store: Handle) -> Option<[u8; 32]> {
        let mut size = 0u32;
        if CryptMsgGetParam(
            message,
            CMSG_SIGNER_CERT_INFO_PARAM,
            0,
            std::ptr::null_mut(),
            &mut size,
        ) == 0
            || size == 0
        {
            return None;
        }
        let mut signer = vec![0u8; size as usize];
        if CryptMsgGetParam(
            message,
            CMSG_SIGNER_CERT_INFO_PARAM,
            0,
            signer.as_mut_ptr() as *mut c_void,
            &mut size,
        ) == 0
        {
            return None;
        }

        let context = CertFindCertificateInStore(
            store,
            X509_ASN_ENCODING | PKCS_7_ASN_ENCODING,
            0,
            CERT_FIND_SUBJECT_CERT,
            signer.as_ptr() as *const c_void,
            std::ptr::null(),
        );
        if context.is_null() {
            return None;
        }
        let hash = certificate_hash(context);
        CertFreeCertificateContext(context);
        hash
    }

    unsafe fn certificate_hash(context: *const CertContext) -> Option<[u8; 32]> {
        let needed = CertGetNameStringW(
            context,
            CERT_NAME_SIMPLE_DISPLAY_TYPE,
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            0,
        );
        if needed <= 1 {
            return None;
        }
        let mut name = vec![0u16; needed as usize];
        let written = CertGetNameStringW(
            context,
            CERT_NAME_SIMPLE_DISPLAY_TYPE,
            0,
            std::ptr::null_mut(),
            name.as_mut_ptr(),
            needed,
        );
        if written <= 1 {
            return None;
        }
        let name = String::from_utf16_lossy(&name[..written as usize - 1]);

        let info = (*context).info;
        if info.is_null() {
            return None;
        }
        let mut spki = [0u8; 32];
        let mut spki_len = spki.len() as u32;
        let ok = CryptHashPublicKeyInfo(
            std::ptr::null_mut(),
            CALG_SHA_256,
            0,
            X509_ASN_ENCODING | PKCS_7_ASN_ENCODING,
            &(*info).public_key_info,
            spki.as_mut_ptr(),
            &mut spki_len,
        );
        if ok == 0 || spki_len as usize != spki.len() {
            return None;
        }

        let mut hasher = Sha256::new();
        hasher.update(name.as_bytes());
        hasher.update(spki);
        Some(hasher.finalize().into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fingerprint_is_196_base64_chars() {
        let fingerprint = synthesize_fingerprint(
            "123456789012345678",
            "987654321",
            r"C:\Program Files\Game\game.exe",
            true,
        );
        assert_eq!(fingerprint.len(), 196);
        let raw = BASE64.decode(&fingerprint).unwrap();
        assert_eq!(raw.len(), 146);
        assert_eq!(raw[0], 0x01);
    }

    #[test]
    fn executable_path_keeps_two_segments() {
        assert_eq!(
            format_executable_path(r"C:\Program Files\Some Game\Game.exe"),
            "some game/game.exe"
        );
    }

    #[test]
    fn missing_metadata_still_builds_a_path() {
        let (path, pe) = resolve_executable("My Game", &[]).unwrap();
        assert!(path.contains("My Game"));
        assert_eq!(pe, cfg!(windows));
    }

    #[cfg(windows)]
    #[test]
    fn reads_pe_headers_of_a_real_executable() {
        let exe = std::env::current_exe().unwrap();
        let header = read_pe(&exe).unwrap();
        let metadata = std::fs::metadata(&exe).unwrap();
        // `file_size` and `size_of_image` are aligned independently, so neither
        // is guaranteed to be larger than the other (a debug test binary often
        // has a slightly larger image size).
        assert_eq!(header.file_size, metadata.len());
        assert!(header.file_size > 0);
        assert!(header.size_of_image > 0);
        assert_ne!(header.headers, [0u8; 32]);
        assert_ne!(header.sections, [0u8; 32]);
    }

    #[test]
    fn helpers_and_launchers_are_ranked_last() {
        assert!(is_helper_binary("unitycrashhandler64.exe"));
        assert!(is_launcher_binary("riot client.exe"));
        assert!(!is_helper_binary("cs2.exe"));
        assert!(!is_launcher_binary("valorant.exe"));
    }
}
