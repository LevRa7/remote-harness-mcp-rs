package funnelproxy

import (
	"context"
	"crypto/subtle"
	"errors"
	"fmt"
	"net"
	"net/http"
	"net/http/httputil"
	"net/url"
	"os"
	"path"
	"strings"
	"time"
)

// EnvTruthy reports whether an environment variable is explicitly set to a
// truthy value ("1", "true", "yes", "on", "t", "y"; case-insensitive).
func EnvTruthy(name string) bool {
	switch strings.ToLower(strings.TrimSpace(os.Getenv(name))) {
	case "1", "true", "yes", "on", "t", "y":
		return true
	default:
		return false
	}
}

// TokenMatches compares candidate against expectedToken in constant time,
// supporting both raw bearer tokens and the "<token>:<password>" 2FA format.
func TokenMatches(candidate, expectedToken string) bool {
	if expectedToken == "" {
		return false
	}
	if subtle.ConstantTimeCompare([]byte(candidate), []byte(expectedToken)) == 1 {
		return true
	}
	if idx := strings.IndexByte(candidate, ':'); idx > 0 {
		return subtle.ConstantTimeCompare([]byte(candidate[:idx]), []byte(expectedToken)) == 1
	}
	return false
}

// IsBrowserNav reports whether r looks like a top-level browser navigation
// rather than an API/SSE client request.
func IsBrowserNav(r *http.Request) bool {
	if r.Method != http.MethodGet {
		return false
	}
	accept := strings.ToLower(r.Header.Get("Accept"))
	if strings.Contains(accept, "text/event-stream") {
		return false
	}
	if strings.EqualFold(r.Header.Get("Sec-Fetch-Dest"), "document") ||
		strings.EqualFold(r.Header.Get("Sec-Fetch-Mode"), "navigate") {
		return true
	}
	ua := strings.ToLower(r.Header.Get("User-Agent"))
	return strings.Contains(accept, "text/html") && strings.Contains(ua, "mozilla")
}

// ClientIPFromRemoteAddr extracts the bare client IP/host from r.RemoteAddr.
func ClientIPFromRemoteAddr(remoteAddr string) string {
	remoteAddr = strings.TrimSpace(remoteAddr)
	if remoteAddr == "" {
		return ""
	}
	if host, _, err := net.SplitHostPort(remoteAddr); err == nil {
		return strings.TrimSpace(host)
	}
	return strings.Trim(remoteAddr, "[]")
}

// NewReverseProxy builds a hardened reverse proxy targeting 127.0.0.1:port.
// It strips untrusted inbound proxy/identity headers, injects a trusted
// X-Rhm-Client-Ip from r.RemoteAddr, disables SSE buffering, and uses a
// dedicated transport with short idle connection pooling.
func NewReverseProxy(port int) *httputil.ReverseProxy {
	target := &url.URL{
		Scheme: "http",
		Host:   fmt.Sprintf("127.0.0.1:%d", port),
	}
	return NewReverseProxyForURL(target)
}

// NewReverseProxyForURL builds a hardened reverse proxy targeting target.
func NewReverseProxyForURL(target *url.URL) *httputil.ReverseProxy {
	proxy := httputil.NewSingleHostReverseProxy(target)
	proxy.FlushInterval = -1
	proxy.Transport = &http.Transport{
		DialContext: (&net.Dialer{
			Timeout:   10 * time.Second,
			KeepAlive: 30 * time.Second,
		}).DialContext,
		MaxIdleConns:          100,
		MaxIdleConnsPerHost:   16,
		IdleConnTimeout:       30 * time.Second,
		TLSHandshakeTimeout:   10 * time.Second,
		ExpectContinueTimeout: 1 * time.Second,
	}

	origDirector := proxy.Director
	proxy.Director = func(req *http.Request) {
		origDirector(req)
		// Strip untrusted client-supplied proxy/identity headers before
		// forwarding so external callers cannot spoof Tailscale identity,
		// host/scheme metadata, or rate-limit client IP keys.
		req.Header.Del("Tailscale-User-Login")
		req.Header.Del("X-Forwarded-Host")
		req.Header.Del("X-Forwarded-Proto")
		req.Header.Del("X-Rhm-Client-Ip")
		if clientIP := ClientIPFromRemoteAddr(req.RemoteAddr); clientIP != "" {
			req.Header.Set("X-Rhm-Client-Ip", clientIP)
		}
	}

	proxy.ErrorHandler = func(w http.ResponseWriter, r *http.Request, err error) {
		if errors.Is(err, context.Canceled) || r.Context().Err() != nil {
			return
		}
		// Log only method and path (never query string) so ?token= credentials
		// never reach stderr logs.
		fmt.Fprintf(os.Stderr, "[tsnet-proxy] %s %s upstream error: %v\n", r.Method, r.URL.Path, err)
		http.Error(w, "Bad Gateway", http.StatusBadGateway)
	}

	return proxy
}

// NewAuthMiddleware wraps next with Funnel path/auth enforcement:
//   - /local/ is always rejected with 403 Forbidden.
//   - Public endpoints (/, /health, /share/*), web dashboard routes (/api/web/*),
//     and browser navigation to /mcp or /sse are forwarded to rhm-node.
//   - All other routes require expectedToken (or <token>:<password>) in the
//     Authorization: Bearer header, or via ?token= unless strictHeaderAuth is true.
func NewAuthMiddleware(next http.Handler, expectedToken string, strictHeaderAuth bool) http.Handler {
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		// Normalize the path before the /local/ blocklist check: path.Clean
		// collapses duplicate slashes and dot segments so "//local/control" or
		// "/./local/control" cannot bypass the proxy-layer block.
		cleanPath := path.Clean(r.URL.Path)
		if cleanPath == "/local" || strings.HasPrefix(cleanPath, "/local/") {
			http.Error(w, "Forbidden", http.StatusForbidden)
			return
		}
		// Match public/web routes against the normalized path too, so a
		// traversal such as "/api/web/../mcp" cannot skip token verification.
		publicOrWeb := cleanPath == "/health" ||
			cleanPath == "/" ||
			strings.HasPrefix(cleanPath, "/share/") ||
			strings.HasPrefix(cleanPath, "/api/web/") ||
			((cleanPath == "/mcp" || cleanPath == "/sse") && IsBrowserNav(r))
		if expectedToken != "" && !publicOrWeb {
			const bearerPrefix = "Bearer "
			authHeader := r.Header.Get("Authorization")
			headerMatch := len(authHeader) >= len(bearerPrefix) &&
				strings.EqualFold(authHeader[:len(bearerPrefix)], bearerPrefix) &&
				TokenMatches(authHeader[len(bearerPrefix):], expectedToken)
			if strictHeaderAuth {
				// SEC-08 strict mode: credentials must travel in the
				// Authorization header; ?token= query auth is rejected
				// (tokens in URLs leak via logs, referrers, and history).
				if !headerMatch {
					http.Error(w, "Unauthorized", http.StatusUnauthorized)
					return
				}
			} else {
				queryMatch := TokenMatches(r.URL.Query().Get("token"), expectedToken)
				if !headerMatch && !queryMatch {
					http.Error(w, "Unauthorized", http.StatusUnauthorized)
					return
				}
			}
		}
		next.ServeHTTP(w, r)
	})
}

// NewHandler constructs the full Funnel proxy handler for 127.0.0.1:port.
func NewHandler(port int, expectedToken string, strictHeaderAuth bool) http.Handler {
	return NewAuthMiddleware(NewReverseProxy(port), expectedToken, strictHeaderAuth)
}

// NewServer constructs an http.Server with hardened header and idle timeouts.
// ReadTimeout and WriteTimeout are intentionally omitted so long-lived SSE
// streams remain uninterrupted.
func NewServer(handler http.Handler) *http.Server {
	return &http.Server{
		Handler:           handler,
		ReadHeaderTimeout: 15 * time.Second,
		IdleTimeout:       120 * time.Second,
	}
}
