use super::error::SyncError;
use super::models::OAuthTokens;
use serde::Deserialize;

/// Google OAuth2 client ID — registered for ClipPaste desktop app.
/// This is safe to embed in client code (Google's recommendation for desktop apps).
const CLIENT_ID: &str = "86720235538-se3b18mq13hs8odmakbjkmflkfd91rgr.apps.googleusercontent.com";
const CLIENT_SECRET: &str = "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";
const AUTH_URL: &str = "https://accounts.google.com/o/oauth2/v2/auth";
const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
const USERINFO_URL: &str = "https://www.googleapis.com/oauth2/v2/userinfo";

/// Scope: only access app-specific hidden folder on Drive
const SCOPE: &str = "https://www.googleapis.com/auth/drive.appdata openid email";

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    refresh_token: Option<String>,
    expires_in: u64,
}

#[derive(Deserialize)]
#[allow(dead_code)]
struct UserInfo {
    email: String,
    name: Option<String>,
}

/// How long the user has to get through Google's consent screen.
const AUTH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);

/// Start the OAuth2 authorization flow:
/// 1. Start a local HTTP server on a random port
/// 2. Open the user's browser to Google's consent screen
/// 3. Wait for the redirect callback with the auth code
/// 4. Exchange the code for tokens
pub async fn authorize() -> Result<(OAuthTokens, String), SyncError> {
    // Bind the callback server up front and keep it. Picking a port with a
    // throwaway listener and binding again later left a gap in which another
    // process could take the port and receive the authorization code.
    let server = tiny_http::Server::http("127.0.0.1:0")
        .map_err(|e| SyncError::Auth(format!("Failed to start callback server: {}", e)))?;
    let port = server
        .server_addr()
        .to_ip()
        .map(|addr| addr.port())
        .ok_or_else(|| SyncError::Auth("Failed to get callback port".into()))?;

    let redirect_uri = format!("http://127.0.0.1:{}", port);

    // `state` ties the callback to this request: without it any local page or
    // process that found the port could hand us an authorization code for *its*
    // Google account, and the clipboard history would sync into that account.
    // PKCE additionally makes an intercepted code useless without the verifier.
    let state = random_token();
    let code_verifier = random_token();

    // Build authorization URL
    let auth_url = format!(
        "{}?client_id={}&redirect_uri={}&response_type=code&scope={}&access_type=offline&prompt=consent&state={}&code_challenge={}&code_challenge_method=S256",
        AUTH_URL,
        urlencoded(CLIENT_ID),
        urlencoded(&redirect_uri),
        urlencoded(SCOPE),
        urlencoded(&state),
        urlencoded(&pkce_challenge(&code_verifier)),
    );

    // Open browser (platform-specific)
    #[cfg(target_os = "windows")]
    let open_result = std::process::Command::new("rundll32")
        .args(["url.dll,FileProtocolHandler", &auth_url])
        .spawn();
    #[cfg(target_os = "macos")]
    let open_result = std::process::Command::new("open").arg(&auth_url).spawn();
    #[cfg(target_os = "linux")]
    let open_result = std::process::Command::new("xdg-open")
        .arg(&auth_url)
        .spawn();

    if let Err(e) = open_result {
        log::error!("Failed to open browser: {}", e);
        return Err(SyncError::Auth(format!(
            "Failed to open browser: {}. Please open this URL manually: {}",
            e, auth_url
        )));
    }

    // tiny_http is blocking, so wait for the callback on the blocking pool.
    let code = tokio::task::spawn_blocking(move || wait_for_callback(&server, &state))
        .await
        .map_err(|e| SyncError::Auth(format!("Callback server task failed: {}", e)))??;

    // Exchange code for tokens
    let tokens = exchange_code(&code, &redirect_uri, &code_verifier).await?;

    // Get user email
    let email = get_user_email(&tokens.access_token).await?;

    Ok((tokens, email))
}

/// Serve the loopback redirect until Google sends the user back, the user denies
/// access, or `AUTH_TIMEOUT` passes. Returns the authorization code.
fn wait_for_callback(
    server: &tiny_http::Server,
    expected_state: &str,
) -> Result<String, SyncError> {
    let deadline = std::time::Instant::now() + AUTH_TIMEOUT;

    loop {
        // One overall deadline, so a browser that keeps asking for /favicon.ico
        // cannot push it back. `recv_timeout` answers `Ok(None)` when the time is
        // up — that used to be treated as "keep waiting", so an abandoned sign-in
        // never returned and the Connect button stayed busy until the app restarted.
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        let request = match server.recv_timeout(remaining) {
            Ok(Some(req)) => req,
            Ok(None) => {
                return Err(SyncError::Auth(
                    "Timed out waiting for authorization".into(),
                ))
            }
            Err(e) => return Err(SyncError::Auth(format!("Callback server error: {}", e))),
        };

        let url = request.url().to_string();
        let code = extract_query_param(&url, "code");
        let error = extract_query_param(&url, "error");

        if code.is_none() && error.is_none() {
            // favicon.ico and other requests browsers make on their own
            let _ = request.respond(tiny_http::Response::from_string("").with_status_code(204));
            continue;
        }

        if extract_query_param(&url, "state").as_deref() != Some(expected_state) {
            log::warn!("SYNC: Ignored an OAuth callback with a missing or wrong state");
            respond_html(
                request,
                400,
                "<h2>Authorization failed</h2><p>This sign-in link does not belong to the request ClipPaste started. Please try again from ClipPaste.</p>",
            );
            continue;
        }

        if let Some(code) = code {
            respond_html(
                request,
                200,
                "<h2>Authorization successful!</h2><p>You can close this tab and return to ClipPaste.</p>",
            );
            return Ok(code);
        }

        let error = error.unwrap_or_default();
        respond_html(
            request,
            200,
            &format!(
                "<h2>Authorization failed</h2><p>{}</p>",
                html_escape(&error)
            ),
        );
        return Err(SyncError::Auth(format!(
            "Authorization was not granted: {}",
            error
        )));
    }
}

fn respond_html(request: tiny_http::Request, status: u16, body: &str) {
    let mut response =
        tiny_http::Response::from_string(format!("<html><body>{}</body></html>", body))
            .with_status_code(status);
    if let Ok(header) =
        tiny_http::Header::from_bytes(&b"Content-Type"[..], &b"text/html; charset=utf-8"[..])
    {
        response = response.with_header(header);
    }
    let _ = request.respond(response);
}

fn html_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// 64 hex characters from the OS random source (two v4 UUIDs) — long enough for
/// an OAuth `state` and inside the 43–128 character range PKCE requires.
fn random_token() -> String {
    format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    )
}

/// PKCE S256 challenge: base64url(sha256(verifier)), unpadded (RFC 7636 §4.2).
fn pkce_challenge(verifier: &str) -> String {
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
    use sha2::{Digest, Sha256};
    URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

/// Exchange authorization code for access + refresh tokens.
async fn exchange_code(
    code: &str,
    redirect_uri: &str,
    code_verifier: &str,
) -> Result<OAuthTokens, SyncError> {
    let client = crate::sync::http_client();
    let resp = client
        .post(TOKEN_URL)
        .form(&[
            ("code", code),
            ("client_id", CLIENT_ID),
            ("client_secret", CLIENT_SECRET),
            ("redirect_uri", redirect_uri),
            ("code_verifier", code_verifier),
            ("grant_type", "authorization_code"),
        ])
        .send()
        .await
        .map_err(|e| SyncError::Network(format!("Token exchange failed: {}", e)))?;

    if !resp.status().is_success() {
        let body = resp.text().await.unwrap_or_default();
        return Err(SyncError::Auth(format!("Token exchange failed: {}", body)));
    }

    let token_resp: TokenResponse = resp
        .json()
        .await
        .map_err(|e| SyncError::Auth(format!("Failed to parse token response: {}", e)))?;

    let refresh_token = token_resp
        .refresh_token
        .ok_or_else(|| SyncError::Auth("No refresh token received".into()))?;

    Ok(OAuthTokens {
        access_token: token_resp.access_token,
        refresh_token,
        expires_at: chrono::Utc::now().timestamp() + token_resp.expires_in as i64,
    })
}

/// Refresh an expired access token using the refresh token.
pub async fn refresh_token(refresh_token: &str) -> Result<OAuthTokens, SyncError> {
    let client = crate::sync::http_client();
    let resp = client
        .post(TOKEN_URL)
        .form(&[
            ("refresh_token", refresh_token),
            ("client_id", CLIENT_ID),
            ("client_secret", CLIENT_SECRET),
            ("grant_type", "refresh_token"),
        ])
        .send()
        .await
        .map_err(|e| SyncError::Network(format!("Token refresh failed: {}", e)))?;

    if !resp.status().is_success() {
        let body = resp.text().await.unwrap_or_default();
        return Err(SyncError::Auth(format!("Token refresh failed: {}", body)));
    }

    let token_resp: TokenResponse = resp
        .json()
        .await
        .map_err(|e| SyncError::Auth(format!("Failed to parse refresh response: {}", e)))?;

    Ok(OAuthTokens {
        access_token: token_resp.access_token,
        refresh_token: token_resp
            .refresh_token
            .unwrap_or_else(|| refresh_token.to_string()),
        expires_at: chrono::Utc::now().timestamp() + token_resp.expires_in as i64,
    })
}

/// Get user's email from Google userinfo endpoint.
async fn get_user_email(access_token: &str) -> Result<String, SyncError> {
    let client = crate::sync::http_client();
    let resp = client
        .get(USERINFO_URL)
        .bearer_auth(access_token)
        .send()
        .await
        .map_err(|e| SyncError::Network(format!("Failed to get user info: {}", e)))?;

    if !resp.status().is_success() {
        return Err(SyncError::Auth("Failed to get user email".into()));
    }

    let info: UserInfo = resp
        .json()
        .await
        .map_err(|e| SyncError::Auth(format!("Failed to parse user info: {}", e)))?;

    Ok(info.email)
}

/// Revoke access (disconnect).
pub async fn revoke_token(token: &str) -> Result<(), SyncError> {
    let client = crate::sync::http_client();
    let _ = client
        .post("https://oauth2.googleapis.com/revoke")
        .form(&[("token", token)])
        .send()
        .await;
    Ok(())
}

fn extract_query_param(url: &str, param: &str) -> Option<String> {
    let query = url.split('?').nth(1)?;
    for pair in query.split('&') {
        let mut kv = pair.splitn(2, '=');
        if let (Some(key), Some(value)) = (kv.next(), kv.next()) {
            if key == param {
                return Some(urlencoded_decode(value));
            }
        }
    }
    None
}

fn urlencoded(s: &str) -> String {
    let mut result = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                result.push(b as char);
            }
            _ => {
                result.push_str(&format!("%{:02X}", b));
            }
        }
    }
    result
}

fn urlencoded_decode(s: &str) -> String {
    let mut result = Vec::new();
    let mut chars = s.bytes();
    while let Some(b) = chars.next() {
        if b == b'%' {
            let hi = chars.next().unwrap_or(b'0');
            let lo = chars.next().unwrap_or(b'0');
            let byte =
                u8::from_str_radix(&format!("{}{}", hi as char, lo as char), 16).unwrap_or(0);
            result.push(byte);
        } else if b == b'+' {
            result.push(b' ');
        } else {
            result.push(b);
        }
    }
    String::from_utf8_lossy(&result).to_string()
}

#[cfg(test)]
mod tests {
    use super::{extract_query_param, html_escape, pkce_challenge, random_token};

    /// Test vector from RFC 7636, appendix B.
    #[test]
    fn pkce_challenge_matches_the_rfc_example() {
        assert_eq!(
            pkce_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }

    #[test]
    fn random_tokens_are_long_and_distinct() {
        let (a, b) = (random_token(), random_token());
        assert_eq!(a.len(), 64);
        assert_ne!(a, b);
    }

    #[test]
    fn callback_query_params_are_decoded() {
        let url = "/?state=abc&code=4%2F0AX4&scope=email+openid";
        assert_eq!(extract_query_param(url, "code").as_deref(), Some("4/0AX4"));
        assert_eq!(extract_query_param(url, "state").as_deref(), Some("abc"));
        assert_eq!(extract_query_param(url, "error"), None);
    }

    #[test]
    fn error_text_is_escaped_before_it_reaches_the_page() {
        assert_eq!(html_escape("<b>&\"x\""), "&lt;b&gt;&amp;&quot;x&quot;");
    }
}
