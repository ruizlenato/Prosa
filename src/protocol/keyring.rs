// Read-back verification and fail-closed key handling adapted from ZapFast (MIT License).

use std::error::Error;
use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;

use windows::Win32::Foundation::ERROR_NOT_ENOUGH_MEMORY;
use windows::Win32::Security::Credentials::*;
use windows::core::{PCWSTR, PWSTR};
use zeroize::Zeroizing;

const TARGET: &str = "com.prosa.desktop/master_key";

fn to_wide(s: &str) -> Vec<u16> {
    OsStr::new(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

fn format_cred_error(op: &str, err: &windows::core::Error) -> String {
    if err.code() == ERROR_NOT_ENOUGH_MEMORY.to_hresult() {
        "Windows Credential Manager is full. Remove unused credentials and try again.".to_string()
    } else {
        format!("{op} failed: {err}")
    }
}

pub fn set_key(key: &[u8; 32]) -> Result<(), Box<dyn Error + Send + Sync>> {
    let hex_key = Zeroizing::new(hex::encode(key));
    let wide = Zeroizing::new(OsStr::new(hex_key.as_str()).encode_wide().collect::<Vec<u16>>());
    let target = to_wide(TARGET);

    let cred = CREDENTIALW {
        Type: CRED_TYPE_GENERIC,
        TargetName: PWSTR(target.as_ptr().cast_mut()),
        CredentialBlobSize: (wide.len() * 2) as u32,
        CredentialBlob: wide.as_ptr() as *mut u8,
        Persist: CRED_PERSIST_LOCAL_MACHINE,
        ..Default::default()
    };

    unsafe {
        CredWriteW(&cred, 0).map_err(|e| format_cred_error("CredWriteW", &e))?;
    }

    // Verify the credential manager persisted the exact key before using it for an encrypted DB.
    let read_back = get_key()?;
    if *read_back != *key {
        return Err("Windows Credential Manager did not retain the encryption key".into());
    }
    Ok(())
}

pub fn get_key() -> Result<Zeroizing<[u8; 32]>, Box<dyn Error + Send + Sync>> {
    let target = to_wide(TARGET);
    let mut pcred: *mut CREDENTIALW = std::ptr::null_mut();

    unsafe {
        CredReadW(PCWSTR(target.as_ptr()), CRED_TYPE_GENERIC, None, &mut pcred)
            .map_err(|e| format_cred_error("CredReadW", &e))?;

        let cred = &*pcred;
        let blob = std::slice::from_raw_parts(cred.CredentialBlob, cred.CredentialBlobSize as usize);

        let utf16 = Zeroizing::new(
            blob.chunks_exact(2)
                .map(|c| u16::from_le_bytes([c[0], c[1]]))
                .collect::<Vec<u16>>(),
        );
        let hex_str = Zeroizing::new(String::from_utf16_lossy(&utf16));

        let mut key = Zeroizing::new([0u8; 32]);
        let decode_res = hex::decode_to_slice(hex_str.trim_end_matches('\0'), key.as_mut());
        CredFree(pcred.cast());
        decode_res.map_err(|e| format!("hex decode: {e}"))?;
        Ok(key)
    }
}

pub fn get_or_create_key(db_path: &Path) -> Result<Zeroizing<[u8; 32]>, Box<dyn Error + Send + Sync>> {
    match get_key() {
        Ok(key) => Ok(key),
        Err(read_err) => {
            // Fail closed: never overwrite or delete an existing database when its key is missing.
            let db_nonempty = std::fs::metadata(db_path).map(|m| m.len() > 0).unwrap_or(false);
            if db_nonempty {
                return Err(format!(
                    "Encrypted database exists but its Windows Credential Manager key could not be read: {read_err}"
                )
                .into());
            }
            let mut key = Zeroizing::new([0u8; 32]);
            getrandom::fill(key.as_mut()).map_err(|e| format!("getrandom failed: {e}"))?;
            set_key(&key)?;
            Ok(key)
        }
    }
}

pub fn delete_key() -> Result<(), Box<dyn Error + Send + Sync>> {
    let target = to_wide(TARGET);
    unsafe {
        CredDeleteW(PCWSTR(target.as_ptr()), CRED_TYPE_GENERIC, None)
            .map_err(|e| format_cred_error("CredDeleteW", &e))?;
    }
    Ok(())
}

pub fn has_key() -> bool {
    get_key().is_ok()
}

#[cfg(test)]
mod tests {
    use super::get_or_create_key;
    use std::io::Write;

    #[test]
    fn get_or_create_key_fails_closed_when_db_exists_without_key() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("messages.db");
        let mut f = std::fs::File::create(&db_path).unwrap();
        f.write_all(b"encrypted-bytes").unwrap();
        drop(f);

        if !super::has_key() {
            let err = get_or_create_key(&db_path).unwrap_err().to_string();
            assert!(err.contains("Encrypted database exists"));
            assert_eq!(std::fs::read(&db_path).unwrap(), b"encrypted-bytes");
        }
    }
}
