//! Antigravity（Google 账号）授权码 + PKCE 登录的纯协议部分。
//!
//! 远程 Web 界面用安装型应用的 `http://localhost:51121/oauth-callback` 回调：
//! 浏览器落不到服务器上也没关系 —— 页面打不开时复制地址栏整条 URL 粘回来，
//! 服务端从 `code`/`state` 查询参数里取值。PKCE verifier 只存在服务端内存，
//! 不落盘、不回显。设备码流程对该 OAuth client 不可用。

use anyhow::{anyhow, Context, Result};
use base64::Engine as _;
use rand::RngCore;
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::gemini_auth::{
    client_id, client_secret, now_ms, GeminiCreds, AUTH_URL, REDIRECT_URI, SCOPES, TOKEN_URL,
};

pub struct Pkce {
    pub verifier: String,
    pub challenge: String,
}

pub fn new_pkce() -> Pkce {
    let mut bytes = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    let verifier = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes);
    let digest = Sha256::digest(verifier.as_bytes());
    let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest);
    Pkce {
        verifier,
        challenge,
    }
}

pub fn new_state() -> String {
    let mut bytes = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

pub fn build_auth_url(state: &str, code_challenge: &str) -> Result<String> {
    Ok(build_auth_url_with(state, code_challenge, &client_id()?))
}

/// 纯构造，便于不依赖进程环境变量测试 URL 参数。
fn build_auth_url_with(state: &str, code_challenge: &str, client: &str) -> String {
    let mut q = url::form_urlencoded::Serializer::new(String::new());
    q.append_pair("client_id", client);
    q.append_pair("redirect_uri", REDIRECT_URI);
    q.append_pair("response_type", "code");
    q.append_pair("scope", &SCOPES.join(" "));
    q.append_pair("access_type", "offline");
    q.append_pair("prompt", "consent");
    q.append_pair("state", state);
    q.append_pair("code_challenge", code_challenge);
    q.append_pair("code_challenge_method", "S256");
    format!("{AUTH_URL}?{}", q.finish())
}

/// 用户可能粘贴裸授权码，也可能粘贴浏览器最终落到的完整 URL。
/// 两种都接受；URL 里的 `state` 交给调用方核对。
pub fn extract_code_and_state(input: &str) -> (String, Option<String>) {
    let trimmed = input.trim();
    if let Ok(url) = url::Url::parse(trimmed) {
        let mut code = None;
        let mut state = None;
        for (k, v) in url.query_pairs() {
            if k == "code" {
                code = Some(v.to_string());
            } else if k == "state" {
                state = Some(v.to_string());
            }
        }
        if let Some(c) = code {
            return (c, state);
        }
    }
    (trimmed.to_string(), None)
}

/// 用授权码换 token；返回可直接落库的完整凭据（含 refresh_token）。
pub async fn exchange_code(code: &str, verifier: &str) -> Result<GeminiCreds> {
    let client_id = client_id()?;
    let client_secret = client_secret()?;
    let resp = crate::adapters::get_client()
        .post(TOKEN_URL)
        .form(&[
            ("grant_type", "authorization_code"),
            ("code", code),
            ("client_id", client_id.as_str()),
            ("client_secret", client_secret.as_str()),
            ("redirect_uri", REDIRECT_URI),
            ("code_verifier", verifier),
        ])
        .send()
        .await
        .context("gemini authorization code exchange failed")?;
    let status = resp.status();
    let body: Value = resp
        .json()
        .await
        .context("gemini token endpoint returned non-JSON")?;
    if !status.is_success() {
        let err = body
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("token_exchange_failed");
        let desc = body
            .get("error_description")
            .and_then(Value::as_str)
            .unwrap_or("");
        return Err(anyhow!("gemini authorization code exchange failed: {err} {desc}"));
    }
    let access_token = body
        .get("access_token")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("token response missing access_token"))?
        .to_string();
    let refresh_token = body
        .get("refresh_token")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("token response missing refresh_token (需要 access_type=offline)"))?
        .to_string();
    let expires_in = body
        .get("expires_in")
        .and_then(Value::as_i64)
        .filter(|v| *v > 0)
        .unwrap_or(3600);
    Ok(GeminiCreds {
        access_token,
        refresh_token,
        scope: body.get("scope").and_then(Value::as_str).map(ToOwned::to_owned),
        token_type: body
            .get("token_type")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned),
        expiry_date: Some(now_ms() + expires_in * 1000),
        project_id: None,
        email: None,
        sub: None,
        plan_label: None,
    })
}
#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};

    #[test]
    fn pkce_challenge_is_s256_of_verifier() {
        let p = new_pkce();
        let expect = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(Sha256::digest(p.verifier.as_bytes()));
        assert_eq!(p.challenge, expect);
        assert!(!p.verifier.contains('='));
    }

    #[test]
    fn auth_url_has_required_oauth_params() {
        let url = build_auth_url_with("st", "ch", "test-client");
        assert!(url.starts_with(AUTH_URL));
        assert!(url.contains("client_id=test-client"));
        assert!(url.contains("redirect_uri=http%3A%2F%2Flocalhost%3A51121%2Foauth-callback"));
        assert!(url.contains("code_challenge_method=S256"));
        assert!(url.contains("access_type=offline"));
        assert!(url.contains("state=st"));
    }

    #[test]
    fn accepts_bare_code_or_full_callback_url() {
        assert_eq!(extract_code_and_state(" 4/abc "), ("4/abc".to_string(), None));
        let (code, state) = extract_code_and_state(
            "http://localhost:51121/oauth-callback?code=4%2Fxyz&state=abc",
        );
        assert_eq!(code, "4/xyz");
        assert_eq!(state.as_deref(), Some("abc"));
    }
}
