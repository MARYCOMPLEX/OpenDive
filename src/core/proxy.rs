//! Proxy auto-detection fixing official Skydive.exe's bug:
//!   1. Respects HTTPS_PROXY / HTTP_PROXY / ALL_PROXY environment variables
//!   2. Reads Windows WinINet registry (HKCU\...\Internet Settings\ProxyEnable + ProxyServer)
//!   3. Provides direct TUN fallback so BOTH System-Proxy and TUN-mode users connect cleanly!

use crate::platform::win32;
use std::ptr;

#[derive(Clone, Debug)]
pub struct DetectedProxy {
    pub url: String,
    pub source: &'static str,
}

pub fn detect_proxy() -> Option<DetectedProxy> {
    for (key, src) in [
        ("HTTPS_PROXY", "env:HTTPS_PROXY"),
        ("https_proxy", "env:https_proxy"),
        ("ALL_PROXY", "env:ALL_PROXY"),
        ("all_proxy", "env:all_proxy"),
        ("HTTP_PROXY", "env:HTTP_PROXY"),
        ("http_proxy", "env:http_proxy"),
    ] {
        if let Ok(val) = std::env::var(key) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return Some(DetectedProxy {
                    url: normalize_proxy_url(trimmed),
                    source: src,
                });
            }
        }
    }

    if let Some(win_proxy) = read_windows_system_proxy() {
        return Some(DetectedProxy {
            url: win_proxy,
            source: "wininet:registry",
        });
    }
    None
}

fn normalize_proxy_url(raw: &str) -> String {
    if raw.contains("://") {
        raw.to_string()
    } else {
        format!("http://{}", raw)
    }
}

fn parse_proxy_server_string(s: &str) -> Option<String> {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return None;
    }
    // Format can be "127.0.0.1:7890" OR "http=127.0.0.1:7890;https=127.0.0.1:7890;socks=127.0.0.1:7891"
    if trimmed.contains('=') {
        let mut https_cand = None;
        let mut http_cand = None;
        let mut socks_cand = None;
        for part in trimmed.split(';') {
            let mut kv = part.splitn(2, '=');
            let k = kv.next()?.trim().to_ascii_lowercase();
            let v = kv.next()?.trim();
            if v.is_empty() {
                continue;
            }
            match k.as_str() {
                "https" => https_cand = Some(normalize_proxy_url(v)),
                "http" => http_cand = Some(normalize_proxy_url(v)),
                "socks" => {
                    let u = if v.contains("://") {
                        v.to_string()
                    } else {
                        format!("socks5h://{}", v)
                    };
                    socks_cand = Some(u);
                }
                _ => {}
            }
        }
        https_cand.or(http_cand).or(socks_cand)
    } else {
        Some(normalize_proxy_url(trimmed))
    }
}

fn read_windows_system_proxy() -> Option<String> {
    unsafe {
        let subkey = win32::wide(r"Software\Microsoft\Windows\CurrentVersion\Internet Settings");
        let mut hkey: win32::HKEY = ptr::null_mut();
        if win32::RegOpenKeyExW(
            win32::HKEY_CURRENT_USER,
            subkey.as_ptr(),
            0,
            win32::KEY_READ,
            &mut hkey,
        ) != 0
        {
            return None;
        }

        let enabled = reg_read_dword(hkey, "ProxyEnable").unwrap_or(0);
        let server = if enabled != 0 {
            reg_read_string(hkey, "ProxyServer")
        } else {
            None
        };
        win32::RegCloseKey(hkey);

        server.and_then(|s| parse_proxy_server_string(&s))
    }
}

unsafe fn reg_read_dword(hkey: win32::HKEY, name: &str) -> Option<u32> {
    let wname = win32::wide(name);
    let mut ty: win32::DWORD = 0;
    let mut val: u32 = 0;
    let mut sz: win32::DWORD = std::mem::size_of::<u32>() as win32::DWORD;
    if win32::RegQueryValueExW(
        hkey,
        wname.as_ptr(),
        ptr::null_mut(),
        &mut ty,
        (&mut val as *mut u32).cast::<u8>(),
        &mut sz,
    ) == 0
        && ty == win32::REG_DWORD
    {
        Some(val)
    } else {
        None
    }
}

unsafe fn reg_read_string(hkey: win32::HKEY, name: &str) -> Option<String> {
    let wname = win32::wide(name);
    let mut ty: win32::DWORD = 0;
    let mut sz: win32::DWORD = 0;
    if win32::RegQueryValueExW(
        hkey,
        wname.as_ptr(),
        ptr::null_mut(),
        &mut ty,
        ptr::null_mut(),
        &mut sz,
    ) != 0
        || (ty != win32::REG_SZ && ty != win32::REG_EXPAND_SZ)
        || sz == 0
    {
        return None;
    }
    let mut buf = vec![0u8; sz as usize];
    if win32::RegQueryValueExW(
        hkey,
        wname.as_ptr(),
        ptr::null_mut(),
        &mut ty,
        buf.as_mut_ptr(),
        &mut sz,
    ) != 0
    {
        return None;
    }
    let u16s: Vec<u16> = buf[..(sz as usize)]
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .take_while(|&ch| ch != 0)
        .collect();
    Some(String::from_utf16_lossy(&u16s))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_proxy_formats() {
        assert_eq!(
            parse_proxy_server_string("127.0.0.1:7890"),
            Some("http://127.0.0.1:7890".to_string())
        );
        assert_eq!(
            parse_proxy_server_string("http=127.0.0.1:8080;https=127.0.0.1:7890"),
            Some("http://127.0.0.1:7890".to_string())
        );
        assert_eq!(
            parse_proxy_server_string("socks=127.0.0.1:1080"),
            Some("socks5h://127.0.0.1:1080".to_string())
        );
    }
}
