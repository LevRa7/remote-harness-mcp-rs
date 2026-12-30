/**
 * Stateless Google Drive OAuth 2.0 Device Flow proxy for Remote Harness MCP.
 *
 * Keeps GOOGLE_CLIENT_ID and GOOGLE_CLIENT_SECRET strictly server-side
 * (Cloudflare Worker Secrets) so open-source binaries and repositories never
 * contain Google OAuth client secrets.
 *
 * User files NEVER pass through this worker; clients upload directly to
 * https://www.googleapis.com/upload/drive/v3/files using their local token.
 *
 * Endpoints:
 *   GET  /health       -> 200 {"ok": true, "configured": boolean}
 *   POST /device/code  -> proxies to https://oauth2.googleapis.com/device/code
 *                         (enforces non-sensitive drive.file scope only)
 *   POST /token        -> proxies to https://oauth2.googleapis.com/token
 *                         (allows only device_code and refresh_token grants)
 */

const GOOGLE_DEVICE_CODE_URL = "https://oauth2.googleapis.com/device/code";
const GOOGLE_TOKEN_URL = "https://oauth2.googleapis.com/token";
const ALLOWED_SCOPE = "https://www.googleapis.com/auth/drive.file";
const DEVICE_CODE_GRANT = "urn:ietf:params:oauth:grant-type:device_code";
const REFRESH_TOKEN_GRANT = "refresh_token";
const MAX_BODY_BYTES = 8 * 1024;

function jsonResponse(payload, status = 200) {
  return new Response(JSON.stringify(payload), {
    status,
    headers: {
      "Content-Type": "application/json; charset=utf-8",
      "Cache-Control": "no-store",
    },
  });
}

async function readFormBody(request) {
  const raw = await request.text();
  if (raw.length > MAX_BODY_BYTES) {
    return { error: jsonResponse({ error: "payload_too_large" }, 413) };
  }
  return { params: new URLSearchParams(raw) };
}

async function forwardForm(targetUrl, params) {
  const upstream = await fetch(targetUrl, {
    method: "POST",
    headers: {
      "Content-Type": "application/x-www-form-urlencoded",
      Accept: "application/json",
    },
    body: params.toString(),
  });
  const text = await upstream.text();
  return new Response(text, {
    status: upstream.status,
    headers: {
      "Content-Type": "application/json; charset=utf-8",
      "Cache-Control": "no-store",
    },
  });
}

export default {
  async fetch(request, env) {
    const url = new URL(request.url);
    const clientId = (env.GOOGLE_CLIENT_ID || "").trim();
    const clientSecret = (env.GOOGLE_CLIENT_SECRET || "").trim();

    if (request.method === "GET" && (url.pathname === "/" || url.pathname === "/health")) {
      return jsonResponse({
        ok: true,
        service: "rhm-gdrive-oauth-proxy",
        configured: Boolean(clientId && clientSecret),
      });
    }

    if (request.method !== "POST") {
      return jsonResponse({ error: "method_not_allowed" }, 405);
    }

    if (!clientId || !clientSecret) {
      return jsonResponse(
        {
          error: "proxy_not_configured",
          error_description: "GOOGLE_CLIENT_ID / GOOGLE_CLIENT_SECRET are not set on the worker.",
        },
        503
      );
    }

    if (url.pathname === "/device/code") {
      const { params, error } = await readFormBody(request);
      if (error) return error;
      const requestedScope = (params.get("scope") || ALLOWED_SCOPE).trim();
      if (requestedScope !== ALLOWED_SCOPE) {
        return jsonResponse(
          {
            error: "invalid_scope",
            error_description: `Only ${ALLOWED_SCOPE} is allowed.`,
          },
          400
        );
      }
      const outbound = new URLSearchParams({
        client_id: clientId,
        scope: ALLOWED_SCOPE,
      });
      return forwardForm(GOOGLE_DEVICE_CODE_URL, outbound);
    }

    if (url.pathname === "/token") {
      const { params, error } = await readFormBody(request);
      if (error) return error;
      const grantType = (params.get("grant_type") || "").trim();
      if (grantType !== DEVICE_CODE_GRANT && grantType !== REFRESH_TOKEN_GRANT) {
        return jsonResponse({ error: "unsupported_grant_type" }, 400);
      }

      const outbound = new URLSearchParams({
        client_id: clientId,
        client_secret: clientSecret,
        grant_type: grantType,
      });

      if (grantType === DEVICE_CODE_GRANT) {
        const deviceCode = (params.get("device_code") || "").trim();
        if (!deviceCode) {
          return jsonResponse({ error: "invalid_request", error_description: "device_code is required" }, 400);
        }
        outbound.set("device_code", deviceCode);
      } else {
        const refreshToken = (params.get("refresh_token") || "").trim();
        if (!refreshToken) {
          return jsonResponse({ error: "invalid_request", error_description: "refresh_token is required" }, 400);
        }
        outbound.set("refresh_token", refreshToken);
      }

      return forwardForm(GOOGLE_TOKEN_URL, outbound);
    }

    return jsonResponse({ error: "not_found" }, 404);
  },
};
