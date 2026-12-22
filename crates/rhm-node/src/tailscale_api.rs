use reqwest::Client;
use serde_json::json;
use std::env;
use std::error::Error;
use std::time::Duration;

/// Exchange OAuth secrets for an Ephemeral Auth Key linked to `tag:mcp`
pub async fn get_ephemeral_auth_key() -> Result<String, Box<dyn Error>> {
    // We expect these to be populated by the `.env` or system environment
    let client_id =
        env::var("TS_CLIENT_ID").map_err(|_| "TS_CLIENT_ID environment variable is missing")?;
    let client_secret = env::var("TS_CLIENT_SECRET")
        .map_err(|_| "TS_CLIENT_SECRET environment variable is missing")?;

    let client = Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(30))
        .build()?;

    // 1. Obtain OAuth Bearer token
    let token_resp = client
        .post("https://api.tailscale.com/api/v2/oauth/token")
        .basic_auth(&client_id, Some(&client_secret))
        .form(&[("grant_type", "client_credentials")])
        .send()
        .await?
        .error_for_status()?;

    let token_json: serde_json::Value = token_resp.json().await?;
    let access_token = token_json["access_token"]
        .as_str()
        .ok_or("Failed to extract access_token from response")?;

    // 2. Generate Ephemeral Auth Key
    let payload = json!({
        "capabilities": {
            "devices": {
                "create": {
                    "reusable": false,
                    "ephemeral": true,
                    "preauthorized": true,
                    "tags": ["tag:mcp"]
                }
            }
        }
    });

    let key_resp = client
        .post("https://api.tailscale.com/api/v2/tailnet/-/keys")
        .bearer_auth(access_token)
        .json(&payload)
        .send()
        .await?
        .error_for_status()?;

    let key_json: serde_json::Value = key_resp.json().await?;
    let auth_key = key_json["key"]
        .as_str()
        .ok_or("Failed to extract ephemeral key from response")?
        .to_string();

    Ok(auth_key)
}
