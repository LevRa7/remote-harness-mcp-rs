# Remote Harness MCP — Google Drive OAuth Proxy (Cloudflare Worker)

Stateless OAuth 2.0 Device Flow token-exchange proxy for `share_gdrive`.
`GOOGLE_CLIENT_ID` and `GOOGLE_CLIENT_SECRET` live **only** in Cloudflare Worker Secrets and are never committed to git or embedded into release binaries.

## Deploy

```bash
cd cloudflare/gdrive-oauth-proxy
npx wrangler login
npx wrangler secret put GOOGLE_CLIENT_ID
npx wrangler secret put GOOGLE_CLIENT_SECRET
npx wrangler deploy
```

After `wrangler deploy`, Cloudflare prints your public worker URL, e.g.:
`https://rhm-gdrive-oauth-proxy.<your-subdomain>.workers.dev`

Verify health:
```bash
curl https://rhm-gdrive-oauth-proxy.<your-subdomain>.workers.dev/health
# {"ok":true,"service":"rhm-gdrive-oauth-proxy","configured":true}
```

## Wire into Remote Harness MCP

- **GitHub Actions (Rust releases):** add Repository Variable (NOT Secret)
  `RHM_GDRIVE_OAUTH_PROXY_URL = https://rhm-gdrive-oauth-proxy.<your-subdomain>.workers.dev`
- **Python (`remote-harness-mcp`):** set `DEFAULT_OAUTH_PROXY_URL` in `core/gdrive_transfer.py` or runtime env `RHM_GDRIVE_OAUTH_PROXY_URL`.
- **Per-node override:** set `RHM_GDRIVE_OAUTH_PROXY_URL` or put `{"oauth_proxy_url": "https://..."}` into `~/.config/remote-harness-mcp/gdrive_client.json`.
