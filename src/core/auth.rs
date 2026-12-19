use serde::Deserialize;
use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Clone)]
pub struct CodexAuth {
    pub access_token: String,
    pub account_id: Option<String>,
    pub plan_type: Option<String>,
    pub exp_unix: Option<u64>,
    pub email: Option<String>,
}

impl CodexAuth {
    pub fn is_expiring_soon(&self, grace_secs: u64) -> bool {
        if let Some(exp) = self.exp_unix {
            let now = now_unix_secs();
            exp <= now.saturating_add(grace_secs)
        } else {
            false
        }
    }
}

pub fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[derive(Default, Clone, Debug)]
pub struct JwtClaims {
    pub exp_unix: Option<u64>,
    pub plan_type: Option<String>,
    pub account_id: Option<String>,
    pub email: Option<String>,
}

#[derive(Deserialize)]
struct AuthFile {
    tokens: Option<AuthTokens>,
}

#[derive(Deserialize)]
struct AuthTokens {
    access_token: Option<String>,
    id_token: Option<String>,
    account_id: Option<String>,
}

pub fn codex_auth_path() -> Result<PathBuf, String> {
    if let Ok(home) = std::env::var("CODEX_HOME") {
        let p = PathBuf::from(home).join("auth.json");
        if p.exists() {
            return Ok(p);
        }
    }
    let profile = std::env::var("USERPROFILE")
        .map_err(|_| "USERPROFILE environment variable not set".to_string())?;
    Ok(PathBuf::from(profile).join(".codex").join("auth.json"))
}

pub fn load_codex_auth() -> Result<CodexAuth, String> {
    let path = codex_auth_path()?;
    let text = fs::read_to_string(&path)
        .map_err(|e| format!("Failed reading Codex auth ({}): {}", path.display(), e))?;
    let parsed: AuthFile = serde_json::from_str(&text)
        .map_err(|e| format!("Invalid Codex auth.json format: {}", e))?;
    let tokens = parsed.tokens.ok_or_else(|| {
        "Codex auth.json missing 'tokens' section. Please sign in via Codex.".to_string()
    })?;
    let access_token = tokens
        .access_token
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| {
            "Codex auth.json missing access_token. Please sign in via Codex.".to_string()
        })?;

    let at_claims = decode_jwt_claims(&access_token);
    let id_claims = tokens
        .id_token
        .as_deref()
        .map(decode_jwt_claims)
        .unwrap_or_default();

    Ok(CodexAuth {
        access_token,
        account_id: tokens
            .account_id
            .filter(|s| !s.trim().is_empty())
            .or(at_claims.account_id)
            .or(id_claims.account_id),
        plan_type: at_claims.plan_type.or(id_claims.plan_type),
        exp_unix: at_claims.exp_unix,
        email: id_claims.email.or(at_claims.email),
    })
}

fn b64url_decode(input: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let mut acc: u32 = 0;
    let mut bits: u32 = 0;
    for b in input.bytes() {
        let val = match b {
            b'A'..=b'Z' => (b - b'A') as u32,
            b'a'..=b'z' => (b - b'a' + 26) as u32,
            b'0'..=b'9' => (b - b'0' + 52) as u32,
            b'-' | b'+' => 62,
            b'_' | b'/' => 63,
            b'=' => break,
            _ => return None,
        };
        acc = (acc << 6) | val;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((acc >> bits) & 0xFF) as u8);
        }
    }
    Some(out)
}

pub fn decode_jwt_claims(jwt: &str) -> JwtClaims {
    let mut parts = jwt.split('.');
    let _hdr = parts.next();
    let Some(payload) = parts.next() else {
        return JwtClaims::default();
    };
    let Some(bytes) = b64url_decode(payload) else {
        return JwtClaims::default();
    };
    let Ok(v) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return JwtClaims::default();
    };
    let auth_obj = v.get("https://api.openai.com/auth");
    let profile_obj = v.get("https://api.openai.com/profile");

    let exp_unix = v.get("exp").and_then(|x| x.as_u64());
    let plan_type = auth_obj
        .and_then(|a| a.get("chatgpt_plan_type"))
        .and_then(|p| p.as_str())
        .map(|s| s.to_string());
    let account_id = auth_obj
        .and_then(|a| a.get("chatgpt_account_id"))
        .and_then(|p| p.as_str())
        .map(|s| s.to_string());
    let email = v
        .get("email")
        .or_else(|| profile_obj.and_then(|p| p.get("email")))
        .and_then(|e| e.as_str())
        .map(|s| s.to_string());

    JwtClaims {
        exp_unix,
        plan_type,
        account_id,
        email,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_b64url_decode_jwt_claims() {
        // {"exp":4000000000,"https://api.openai.com/auth":{"chatgpt_plan_type":"plus"}}
        let payload = "eyJleHAiOjQwMDAwMDAwMDAsImh0dHBzOi8vYXBpLm9wZW5haS5jb20vYXV0aCI6eyJjaGF0Z3B0X3BsYW5fdHlwZSI6InBsdXMifX0";
        let fake_jwt = format!("hdr.{}.sig", payload);
        let claims = decode_jwt_claims(&fake_jwt);
        assert_eq!(claims.exp_unix, Some(4_000_000_000));
        assert_eq!(claims.plan_type.as_deref(), Some("plus"));
    }
}
