package funnelproxy

import (
	"net/http"
	"net/http/httptest"
	"net/url"
	"testing"
	"time"
)

func TestEnvTruthy(t *testing.T) {
	t.Setenv("RHM_TEST_BOOL", "true")
	if !EnvTruthy("RHM_TEST_BOOL") {
		t.Fatal("expected true to be truthy")
	}
	t.Setenv("RHM_TEST_BOOL", "  YES ")
	if !EnvTruthy("RHM_TEST_BOOL") {
		t.Fatal("expected trimmed YES to be truthy")
	}
	t.Setenv("RHM_TEST_BOOL", "1")
	if !EnvTruthy("RHM_TEST_BOOL") {
		t.Fatal("expected 1 to be truthy")
	}
	t.Setenv("RHM_TEST_BOOL", "0")
	if EnvTruthy("RHM_TEST_BOOL") {
		t.Fatal("expected 0 to be falsy")
	}
	t.Setenv("RHM_TEST_BOOL", "")
	if EnvTruthy("RHM_TEST_BOOL") {
		t.Fatal("expected empty string to be falsy")
	}
}

func TestTokenMatches(t *testing.T) {
	const secret = "tok-abc-123"
	if !TokenMatches(secret, secret) {
		t.Fatal("exact token should match")
	}
	if !TokenMatches(secret+":my-2fa-pass", secret) {
		t.Fatal("2FA <token>:<password> format should match")
	}
	if !TokenMatches(secret+":pass:with:colons", secret) {
		t.Fatal("2FA password containing colons should match")
	}
	if TokenMatches(":my-2fa-pass", secret) {
		t.Fatal("empty token before colon must not match")
	}
	if TokenMatches("wrong", secret) {
		t.Fatal("wrong token must not match")
	}
	if TokenMatches(secret, "") {
		t.Fatal("empty expectedToken must not match")
	}
}

func TestClientIPFromRemoteAddr(t *testing.T) {
	cases := []struct {
		in   string
		want string
	}{
		{"203.0.113.9:43210", "203.0.113.9"},
		{"[2001:db8::42]:43210", "2001:db8::42"},
		{"198.51.100.7", "198.51.100.7"},
		{"[2001:db8::1]", "2001:db8::1"},
		{"", ""},
	}
	for _, tc := range cases {
		if got := ClientIPFromRemoteAddr(tc.in); got != tc.want {
			t.Errorf("ClientIPFromRemoteAddr(%q) = %q, want %q", tc.in, got, tc.want)
		}
	}
}

func TestAuthMiddlewareRoutesAndStrictAuth(t *testing.T) {
	const token = "secret-token"
	okNext := http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.WriteHeader(http.StatusOK)
	})

	permissive := NewAuthMiddleware(okNext, token, false)
	strict := NewAuthMiddleware(okNext, token, true)

	doReq := func(h http.Handler, method, target string, headers map[string]string) int {
		req := httptest.NewRequest(method, target, nil)
		for k, v := range headers {
			req.Header.Set(k, v)
		}
		rec := httptest.NewRecorder()
		h.ServeHTTP(rec, req)
		return rec.Code
	}

	// /local/ prefix is always 403 Forbidden, even with valid auth.
	for _, h := range []http.Handler{permissive, strict} {
		if code := doReq(h, http.MethodPost, "/local/control", map[string]string{
			"Authorization": "Bearer " + token,
		}); code != http.StatusForbidden {
			t.Fatalf("expected 403 for /local/control, got %d", code)
		}
	}

	// Public & web routes are forwarded without bearer token.
	for _, path := range []string{"/", "/health", "/share/demo", "/api/web/login", "/api/web/state"} {
		if code := doReq(strict, http.MethodGet, path, nil); code != http.StatusOK {
			t.Fatalf("expected 200 for %s without token, got %d", path, code)
		}
	}

	// Browser navigation to /mcp or /sse is forwarded, while API/SSE clients require auth.
	if code := doReq(strict, http.MethodGet, "/mcp", map[string]string{
		"Sec-Fetch-Dest": "document",
		"Accept":         "text/html",
	}); code != http.StatusOK {
		t.Fatalf("expected 200 for browser nav /mcp, got %d", code)
	}
	if code := doReq(strict, http.MethodGet, "/sse", map[string]string{
		"Sec-Fetch-Mode": "navigate",
		"Accept":         "text/event-stream",
	}); code != http.StatusUnauthorized {
		t.Fatalf("expected 401 when Accept includes text/event-stream, got %d", code)
	}
	if code := doReq(strict, http.MethodPost, "/mcp", nil); code != http.StatusUnauthorized {
		t.Fatalf("expected 401 for unauthenticated POST /mcp, got %d", code)
	}

	// Bearer token and 2FA <token>:<password> succeed in both modes.
	for _, hdr := range []string{"Bearer " + token, "Bearer " + token + ":2fa-secret"} {
		if code := doReq(strict, http.MethodPost, "/mcp", map[string]string{"Authorization": hdr}); code != http.StatusOK {
			t.Fatalf("expected 200 for Authorization %q, got %d", hdr, code)
		}
	}

	// Query ?token= works in permissive mode (including 2FA) and fails in strict mode (SEC-08).
	for _, q := range []string{"/mcp?token=" + token, "/mcp?token=" + token + ":2fa-secret"} {
		if code := doReq(permissive, http.MethodPost, q, nil); code != http.StatusOK {
			t.Fatalf("expected 200 in permissive mode for %s, got %d", q, code)
		}
		if code := doReq(strict, http.MethodPost, q, nil); code != http.StatusUnauthorized {
			t.Fatalf("expected 401 in strict mode for %s, got %d", q, code)
		}
	}
}

func TestAuthMiddlewareCaseInsensitiveBearer(t *testing.T) {
	const token = "secret-token"
	next := http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.WriteHeader(http.StatusOK)
	})
	handler := NewAuthMiddleware(next, token, true)

	for _, hdr := range []string{
		"bearer " + token,
		"BEARER " + token,
		"BeArEr " + token,
	} {
		req := httptest.NewRequest(http.MethodPost, "/mcp", nil)
		req.Header.Set("Authorization", hdr)
		rec := httptest.NewRecorder()
		handler.ServeHTTP(rec, req)
		if rec.Code != http.StatusOK {
			t.Fatalf("expected 200 for Authorization %q, got %d", hdr, rec.Code)
		}
	}

	// A different scheme must still be rejected.
	for _, hdr := range []string{"Token " + token, "Bearer" + token} {
		req := httptest.NewRequest(http.MethodPost, "/mcp", nil)
		req.Header.Set("Authorization", hdr)
		rec := httptest.NewRecorder()
		handler.ServeHTTP(rec, req)
		if rec.Code != http.StatusUnauthorized {
			t.Fatalf("expected 401 for Authorization %q, got %d", hdr, rec.Code)
		}
	}
}

func TestAuthMiddlewareBlocksNormalizedLocalPaths(t *testing.T) {
	const token = "secret-token"
	next := http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.WriteHeader(http.StatusOK)
	})

	for _, strict := range []bool{false, true} {
		handler := NewAuthMiddleware(next, token, strict)
		for _, requestPath := range []string{
			"/local/control",
			"//local/control",
			"/./local/control",
			"/local//control",
			"/foo/../local/control",
			"/local/",
		} {
			req := httptest.NewRequest(http.MethodPost, "/", nil)
			req.URL.Path = requestPath
			req.Header.Set("Authorization", "Bearer "+token)
			rec := httptest.NewRecorder()
			handler.ServeHTTP(rec, req)
			if rec.Code != http.StatusForbidden {
				t.Fatalf("strict=%v: expected 403 for path %q, got %d", strict, requestPath, rec.Code)
			}
		}
	}
}

func TestAuthMiddlewareRejectsWebPathTraversal(t *testing.T) {
	const token = "secret-token"
	next := http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.WriteHeader(http.StatusOK)
	})

	for _, strict := range []bool{false, true} {
		handler := NewAuthMiddleware(next, token, strict)
		req := httptest.NewRequest(http.MethodPost, "/", nil)
		// httptest normalizes some targets; set the raw path explicitly so the
		// traversal reaches NewAuthMiddleware unmodified.
		req.URL.Path = "/api/web/../mcp"
		rec := httptest.NewRecorder()
		handler.ServeHTTP(rec, req)
		if rec.Code != http.StatusUnauthorized {
			t.Fatalf(
				"strict=%v: expected 401 for unauthenticated POST /api/web/../mcp, got %d",
				strict,
				rec.Code,
			)
		}
	}
}

func TestReverseProxyStripsUntrustedHeadersAndSetsClientIP(t *testing.T) {
	var gotHeaders http.Header
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		gotHeaders = r.Header.Clone()
		w.WriteHeader(http.StatusOK)
	}))
	defer upstream.Close()

	u, err := url.Parse(upstream.URL)
	if err != nil {
		t.Fatalf("parse upstream url: %v", err)
	}
	proxy := NewReverseProxyForURL(u)
	if proxy.FlushInterval != -1 {
		t.Fatalf("expected FlushInterval -1, got %d", proxy.FlushInterval)
	}
	tr, ok := proxy.Transport.(*http.Transport)
	if !ok {
		t.Fatalf("expected *http.Transport, got %T", proxy.Transport)
	}
	if tr.IdleConnTimeout <= 0 || tr.IdleConnTimeout > 30*time.Second {
		t.Fatalf("expected short IdleConnTimeout in (0, 30s], got %v", tr.IdleConnTimeout)
	}

	req := httptest.NewRequest(http.MethodGet, "https://node.ts.net/health", nil)
	req.RemoteAddr = "198.51.100.25:55123"
	req.Header.Set("Tailscale-User-Login", "attacker@example.com")
	req.Header.Set("X-Forwarded-Host", "evil.example.com")
	req.Header.Set("X-Forwarded-Proto", "http")
	req.Header.Set("X-Rhm-Client-Ip", "127.0.0.1")

	rec := httptest.NewRecorder()
	proxy.ServeHTTP(rec, req)
	if rec.Code != http.StatusOK {
		t.Fatalf("expected 200 from upstream, got %d", rec.Code)
	}

	for _, stripped := range []string{"Tailscale-User-Login", "X-Forwarded-Host", "X-Forwarded-Proto"} {
		if v := gotHeaders.Get(stripped); v != "" {
			t.Fatalf("expected %s to be stripped, got %q", stripped, v)
		}
	}
	if got := gotHeaders.Get("X-Rhm-Client-Ip"); got != "198.51.100.25" {
		t.Fatalf("expected trusted X-Rhm-Client-Ip=198.51.100.25, got %q", got)
	}
}

func TestReverseProxyErrorHandlerReturns502(t *testing.T) {
	u, _ := url.Parse("http://127.0.0.1:1") // closed port
	proxy := NewReverseProxyForURL(u)

	req := httptest.NewRequest(http.MethodGet, "https://node.ts.net/mcp?token=secret", nil)
	rec := httptest.NewRecorder()
	proxy.ServeHTTP(rec, req)
	if rec.Code != http.StatusBadGateway {
		t.Fatalf("expected 502 Bad Gateway on upstream failure, got %d", rec.Code)
	}
}

func TestNewServerTimeouts(t *testing.T) {
	srv := NewServer(http.NewServeMux())
	if srv.ReadHeaderTimeout != 15*time.Second {
		t.Fatalf("expected ReadHeaderTimeout 15s, got %v", srv.ReadHeaderTimeout)
	}
	if srv.IdleTimeout != 120*time.Second {
		t.Fatalf("expected IdleTimeout 120s, got %v", srv.IdleTimeout)
	}
	if srv.ReadTimeout != 0 || srv.WriteTimeout != 0 {
		t.Fatalf("expected ReadTimeout/WriteTimeout 0 for SSE compatibility, got %v / %v", srv.ReadTimeout, srv.WriteTimeout)
	}
}
