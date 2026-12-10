package main

/*
#include <stdlib.h>
typedef void (*rhm_ts_event_cb)(const char* kind, const char* value);
static void invoke_ts_event_cb(rhm_ts_event_cb cb, const char* kind, const char* value) {
    if (cb != NULL) {
        cb(kind, value);
    }
}
*/
import "C"

import (
	"context"
	"crypto/subtle"
	"fmt"
	"net"
	"net/http"
	"net/http/httputil"
	"net/url"
	"os"
	"path/filepath"
	"regexp"
	"strings"
	"sync"
	"time"
	"unsafe"

	"tailscale.com/tsnet"
)

var (
	emitMu sync.Mutex
	urlRe  = regexp.MustCompile(`https://(?:login\.)?tailscale\.com/\S+`)

	activeMu       sync.Mutex
	activeCancel   context.CancelFunc
	activeServer   *tsnet.Server
	activeListener net.Listener
)

func extractTailscaleURL(s string) string {
	u := urlRe.FindString(s)
	if u == "" {
		return ""
	}
	return strings.TrimRight(u, ".,;)]\"'")
}

// envTruthy reports whether an environment variable is explicitly set to a
// truthy value ("1", "true", "yes", "on", "t", "y"; case-insensitive).
func envTruthy(name string) bool {
	switch strings.ToLower(strings.TrimSpace(os.Getenv(name))) {
	case "1", "true", "yes", "on", "t", "y":
		return true
	default:
		return false
	}
}

//export StopTailscaleFunnel
func StopTailscaleFunnel() {
	activeMu.Lock()
	cancel := activeCancel
	srv := activeServer
	ln := activeListener
	activeCancel = nil
	activeServer = nil
	activeListener = nil
	activeMu.Unlock()

	if cancel != nil {
		cancel()
	}
	if ln != nil {
		_ = ln.Close()
	}
	if srv != nil {
		_ = srv.Close()
	}
}

func sanitizeHostname(raw string) string {
	raw = strings.TrimSpace(strings.ToLower(raw))
	if raw == "" {
		if h, err := os.Hostname(); err == nil {
			raw = strings.TrimSpace(strings.ToLower(h))
		}
	}
	var b strings.Builder
	prevDash := false
	for _, r := range raw {
		isAlnum := (r >= 'a' && r <= 'z') || (r >= '0' && r <= '9')
		if isAlnum {
			b.WriteRune(r)
			prevDash = false
		} else if !prevDash && b.Len() > 0 {
			b.WriteByte('-')
			prevDash = true
		}
		if b.Len() >= 63 {
			break
		}
	}
	res := strings.Trim(b.String(), "-")
	if res == "" {
		return "rhm-node"
	}
	return res
}

// emitEvent safely delivers an event to the optional C callback. A nil
// callback (the backwards-compatible path) is a no-op.
func emitEvent(cb C.rhm_ts_event_cb, kind, value string) {
	if cb == nil {
		return
	}
	emitMu.Lock()
	defer emitMu.Unlock()
	cKind := C.CString(kind)
	cVal := C.CString(value)
	defer C.free(unsafe.Pointer(cKind))
	defer C.free(unsafe.Pointer(cVal))
	C.invoke_ts_event_cb(cb, cKind, cVal)
}

//export StartTailscaleFunnelEx
func StartTailscaleFunnelEx(hostname *C.char, authKey *C.char, stateDir *C.char, targetPort C.int, expectedToken *C.char, eventCb C.rhm_ts_event_cb) {
	goHostname := sanitizeHostname(C.GoString(hostname))
	goAuthKey := C.GoString(authKey)
	goExpectedToken := C.GoString(expectedToken)
	port := int(targetPort)

	// SEC-08: rhm-node bridges --strict-header-auth into this process's
	// environment as RHM_STRICT_HEADER_AUTH before spawning the Funnel helper;
	// honor it here so the public Funnel endpoint rejects ?token= query
	// credentials even before they reach the local Rust server.
	strictHeaderAuth := envTruthy("RHM_STRICT_HEADER_AUTH")

	fmt.Fprintf(os.Stderr, "[tsnet] StartTailscaleFunnelEx entered (hostname=%s, target_port=%d, has_auth_key=%v, strict_header_auth=%v)\n", goHostname, port, goAuthKey != "", strictHeaderAuth)

	// Resolve the state directory: an explicit value wins, otherwise fall back
	// to the historical ./.tsnet-state location made absolute.
	rawStateDir := ""
	if stateDir != nil {
		rawStateDir = strings.TrimSpace(C.GoString(stateDir))
	}
	if rawStateDir == "" {
		rawStateDir = "./.tsnet-state"
	}
	absStateDir, err := filepath.Abs(rawStateDir)
	if err != nil {
		absStateDir = rawStateDir
	}
	if err := os.MkdirAll(absStateDir, 0700); err != nil {
		fmt.Fprintf(os.Stderr, "[tsnet] failed to create state dir %s: %v\n", absStateDir, err)
		emitEvent(eventCb, "error", err.Error())
		return
	}
	fmt.Fprintf(os.Stderr, "[tsnet] state dir: %s\n", absStateDir)

	// Cleanly stop any previously active in-process funnel before starting a new one.
	StopTailscaleFunnel()
	runCtx, runCancel := context.WithCancel(context.Background())

	s := &tsnet.Server{
		Hostname:  goHostname,
		AuthKey:   goAuthKey,
		Ephemeral: false,
		Dir:       absStateDir,
		UserLogf: func(format string, args ...any) {
			msg := fmt.Sprintf(format, args...)
			fmt.Fprintf(os.Stderr, "[tsnet] %s\n", msg)
			if u := extractTailscaleURL(msg); u != "" {
				emitEvent(eventCb, "auth_url", u)
			}
		},
		Logf: func(format string, args ...any) {
			msg := fmt.Sprintf(format, args...)
			if strings.Contains(msg, "login.tailscale.com") ||
				strings.Contains(msg, "AuthURL") ||
				strings.Contains(msg, "NeedsLogin") ||
				strings.Contains(msg, "cert") ||
				strings.Contains(msg, "Cert") ||
				strings.Contains(msg, "acme") ||
				strings.Contains(msg, "ACME") ||
				strings.Contains(msg, "tls") ||
				strings.Contains(msg, "TLS") ||
				strings.Contains(msg, "funnel") ||
				strings.Contains(msg, "Funnel") ||
				strings.Contains(msg, "error") ||
				strings.Contains(msg, "Error") ||
				strings.Contains(msg, "fail") {
				fmt.Fprintf(os.Stderr, "[tsnet-debug] %s\n", msg)
			}
		},
	}

	activeMu.Lock()
	activeCancel = runCancel
	activeServer = s
	activeListener = nil
	activeMu.Unlock()

	defer func() {
		runCancel()
		activeMu.Lock()
		if activeServer == s {
			activeCancel = nil
			activeServer = nil
			activeListener = nil
		}
		activeMu.Unlock()
		_ = s.Close()
	}()

	if err := s.Start(); err != nil {
		if runCtx.Err() != nil {
			return
		}
		fmt.Fprintf(os.Stderr, "[tsnet] s.Start() failed: %v\n", err)
		emitEvent(eventCb, "error", err.Error())
		return
	}
	fmt.Fprintf(os.Stderr, "[tsnet] server started, waiting for Tailscale auth/state...\n")

	// Poll LocalClient status to report AuthURL, BackendState, and capture DNSName.
	stopPoll := make(chan struct{})
	var stopPollOnce sync.Once
	closeStopPoll := func() {
		stopPollOnce.Do(func() {
			close(stopPoll)
		})
	}
	defer closeStopPoll()

	var dnsMu sync.Mutex
	var resolvedDNS string

	var stateMu sync.Mutex
	var inFunnelCheck bool

	go func() {
		lc, err := s.LocalClient()
		if err != nil {
			if runCtx.Err() != nil {
				return
			}
			fmt.Fprintf(os.Stderr, "[tsnet] LocalClient error: %v\n", err)
			emitEvent(eventCb, "error", err.Error())
			return
		}
		lastAuthURL := ""
		lastState := ""
		for {
			select {
			case <-stopPoll:
				return
			case <-runCtx.Done():
				return
			default:
			}
			ctx, cancel := context.WithTimeout(runCtx, 5*time.Second)
			st, err := lc.StatusWithoutPeers(ctx)
			cancel()
			if err != nil {
				if runCtx.Err() != nil {
					return
				}
				fmt.Fprintf(os.Stderr, "[tsnet] status error: %v\n", err)
				select {
				case <-stopPoll:
					return
				case <-runCtx.Done():
					return
				case <-time.After(2 * time.Second):
				}
				continue
			}
			if st.BackendState != "" && st.BackendState != lastState {
				lastState = st.BackendState
				fmt.Fprintf(os.Stderr, "[tsnet] state: %s\n", st.BackendState)
				stateMu.Lock()
				suppress := inFunnelCheck && st.BackendState == "Running"
				if !suppress {
					emitEvent(eventCb, "state", st.BackendState)
				}
				stateMu.Unlock()
			}
			if st.AuthURL != "" && st.AuthURL != lastAuthURL {
				lastAuthURL = st.AuthURL
				fmt.Printf("\n==================================================\n")
				fmt.Printf("Tailscale Authorization URL:\n%s\n", st.AuthURL)
				fmt.Printf("==================================================\n\n")
				os.Stdout.Sync()
				emitEvent(eventCb, "auth_url", st.AuthURL)
			}
			if st.Self != nil && st.Self.DNSName != "" {
				dns := strings.TrimSuffix(st.Self.DNSName, ".")
				dnsMu.Lock()
				resolvedDNS = dns
				dnsMu.Unlock()
			}
			sleepDur := 400 * time.Millisecond
			select {
			case <-stopPoll:
				return
			case <-runCtx.Done():
				return
			case <-time.After(sleepDur):
			}
		}
	}()

	// Wait for Tailscale login/startup to finish, then immediately transition the UI
	// to Step 2 (Verifying / Checking HTTPS & Funnel) before entering ListenFunnel.
	upSt, upErr := s.Up(runCtx)
	if upErr != nil {
		if runCtx.Err() != nil {
			return
		}
		closeStopPoll()
		fmt.Fprintf(os.Stderr, "[tsnet] s.Up() failed: %v\n", upErr)
		emitEvent(eventCb, "error", upErr.Error())
		return
	}
	if upSt != nil && upSt.Self != nil && upSt.Self.DNSName != "" {
		dns := strings.TrimSuffix(upSt.Self.DNSName, ".")
		dnsMu.Lock()
		resolvedDNS = dns
		dnsMu.Unlock()
	}
	stateMu.Lock()
	inFunnelCheck = true
	emitEvent(eventCb, "auth_url", "")
	emitEvent(eventCb, "state", "Verifying")
	stateMu.Unlock()

	// ListenFunnel enables Tailscale Funnel on :443. On accounts where HTTPS Certificates
	// and/or Funnel are not yet enabled, guide the user to the Tailscale admin
	// page and keep polling until they enable it.
	var ln net.Listener
	lastActionURL := ""
	for {
		if runCtx.Err() != nil {
			return
		}
		var err error
		ln, err = s.ListenFunnel("tcp", ":443")
		if err == nil {
			break
		}
		if runCtx.Err() != nil {
			return
		}
		errMsg := err.Error()
		lower := strings.ToLower(errMsg)
		lowerNoURL := strings.ToLower(urlRe.ReplaceAllString(errMsg, ""))
		fmt.Fprintf(os.Stderr, "[tsnet] ListenFunnel error: %s\n", errMsg)

		isHTTPSMissing := strings.Contains(lower, "tailscale.com/s/https") ||
			strings.Contains(lowerNoURL, "https must be enabled") ||
			strings.Contains(lowerNoURL, "https is not enabled") ||
			strings.Contains(lowerNoURL, "enable https") ||
			strings.Contains(lowerNoURL, "magicdns") ||
			strings.Contains(lowerNoURL, "certificate") ||
			strings.Contains(lowerNoURL, "https") ||
			strings.Contains(lowerNoURL, "tls")
		isFunnelMissing := strings.Contains(lowerNoURL, "funnel not available") ||
			strings.Contains(lowerNoURL, "funnel is not enabled") ||
			strings.Contains(lowerNoURL, "node does not have the funnel") ||
			strings.Contains(lowerNoURL, "enable funnel") ||
			strings.Contains(lowerNoURL, "nodeattr") ||
			strings.Contains(lowerNoURL, "not allowed") ||
			strings.Contains(lowerNoURL, "not enabled") ||
			strings.Contains(lowerNoURL, "funnel")

		if isHTTPSMissing || isFunnelMissing {
			actionURL := extractTailscaleURL(errMsg)
			stateMu.Lock()
			inFunnelCheck = true
			if isHTTPSMissing {
				emitEvent(eventCb, "state", "NeedsHTTPS")
			} else {
				emitEvent(eventCb, "state", "NeedsFunnel")
			}
			stateMu.Unlock()

			if isHTTPSMissing {
				if actionURL == "" {
					actionURL = "https://login.tailscale.com/admin/dns"
				}
			} else {
				if actionURL == "" {
					if lc, lcErr := s.LocalClient(); lcErr == nil {
						ctx, cancel := context.WithTimeout(runCtx, 5*time.Second)
						if st, stErr := lc.StatusWithoutPeers(ctx); stErr == nil && st.Self != nil && st.Self.ID != "" {
							actionURL = "https://login.tailscale.com/f/funnel?node=" + string(st.Self.ID)
						}
						cancel()
					}
				}
				if actionURL == "" {
					actionURL = "https://login.tailscale.com/admin/acls"
				}
			}
			if actionURL != "" && actionURL != lastActionURL {
				lastActionURL = actionURL
				emitEvent(eventCb, "auth_url", actionURL)
			}
			select {
			case <-runCtx.Done():
				return
			case <-time.After(1500 * time.Millisecond):
			}
			continue
		}

		closeStopPoll()
		if u := extractTailscaleURL(errMsg); u != "" {
			emitEvent(eventCb, "auth_url", u)
		}
		emitEvent(eventCb, "error", errMsg)
		return
	}

	activeMu.Lock()
	if activeServer != s || runCtx.Err() != nil {
		activeMu.Unlock()
		_ = ln.Close()
		return
	}
	activeListener = ln
	activeMu.Unlock()
	defer ln.Close()

	// Ensure we know our MagicDNS hostname before reporting funnel_ready.
	dnsMu.Lock()
	dns := resolvedDNS
	dnsMu.Unlock()
	if dns == "" {
		if lc, lcErr := s.LocalClient(); lcErr == nil {
			ctx, cancel := context.WithTimeout(runCtx, 5*time.Second)
			if st, stErr := lc.StatusWithoutPeers(ctx); stErr == nil && st.Self != nil {
				dns = strings.TrimSuffix(st.Self.DNSName, ".")
			}
			cancel()
		}
	}
	closeStopPoll()
	if runCtx.Err() != nil {
		return
	}
	if dns == "" {
		emitEvent(eventCb, "error", "Tailscale Funnel active but DNSName unavailable")
		return
	}

	// Pre-provision the Let's Encrypt TLS certificate before advertising funnel_ready
	// so the first browser/client HTTPS request does not time out with ERR_SSL_PROTOCOL_ERROR.
	if lc, lcErr := s.LocalClient(); lcErr == nil {
		emitEvent(eventCb, "state", "Provisioning TLS cert...")
		var certErr error
		for attempt := 1; attempt <= 3; attempt++ {
			if runCtx.Err() != nil {
				return
			}
			certCtx, certCancel := context.WithTimeout(runCtx, 45*time.Second)
			_, _, certErr = lc.CertPair(certCtx, dns)
			certCancel()
			if certErr == nil {
				emitEvent(eventCb, "state", "TLS cert ready")
				fmt.Fprintf(os.Stderr, "[tsnet] TLS certificate ready for %s\n", dns)
				break
			}
			if runCtx.Err() != nil {
				return
			}
			fmt.Fprintf(os.Stderr, "[tsnet] CertPair attempt %d/3 for %s failed: %v\n", attempt, dns, certErr)
			if attempt < 3 {
				emitEvent(eventCb, "state", fmt.Sprintf("TLS cert retry %d/3...", attempt+1))
				select {
				case <-runCtx.Done():
					return
				case <-time.After(3 * time.Second):
				}
			}
		}
		if certErr != nil {
			emitEvent(eventCb, "state", fmt.Sprintf("TLS cert warning: %v", certErr))
		}
	}

	if runCtx.Err() != nil {
		return
	}

	// Proxy to local Rust MCP server (FlushInterval=-1 keeps SSE streams unbuffered).
	target := &url.URL{
		Scheme: "http",
		Host:   fmt.Sprintf("127.0.0.1:%d", port),
	}
	proxy := httputil.NewSingleHostReverseProxy(target)
	proxy.FlushInterval = -1

	// Middleware to check the Authorization header and — unless strict header
	// auth is enabled — the ?token= query parameter.
	// Public health endpoints (/ and /health), public shares (/share/),
	// and Web Dashboard API routes (/api/web/) are forwarded to rhm-node
	// (which enforces constant-time token, 2FA, session cookie, and rate-limit auth).
	isBrowserNav := func(r *http.Request) bool {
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
	tokenMatches := func(candidate string) bool {
		if subtle.ConstantTimeCompare([]byte(candidate), []byte(goExpectedToken)) == 1 {
			return true
		}
		if idx := strings.IndexByte(candidate, ':'); idx > 0 {
			return subtle.ConstantTimeCompare([]byte(candidate[:idx]), []byte(goExpectedToken)) == 1
		}
		return false
	}
	authMiddleware := http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if strings.HasPrefix(r.URL.Path, "/local/") {
			http.Error(w, "Forbidden", http.StatusForbidden)
			return
		}
		publicOrWeb := r.URL.Path == "/health" ||
			r.URL.Path == "/" ||
			strings.HasPrefix(r.URL.Path, "/share/") ||
			strings.HasPrefix(r.URL.Path, "/api/web/") ||
			((r.URL.Path == "/mcp" || r.URL.Path == "/sse") && isBrowserNav(r))
		if goExpectedToken != "" && !publicOrWeb {
			authHeader := r.Header.Get("Authorization")
			headerToken := strings.TrimPrefix(authHeader, "Bearer ")
			headerMatch := strings.HasPrefix(authHeader, "Bearer ") && tokenMatches(headerToken)
			if strictHeaderAuth {
				// SEC-08 strict mode: credentials must travel in the
				// Authorization header; ?token= query auth is rejected
				// (tokens in URLs leak via logs, referrers, and history).
				if !headerMatch {
					http.Error(w, "Unauthorized", http.StatusUnauthorized)
					return
				}
			} else {
				queryMatch := tokenMatches(r.URL.Query().Get("token"))
				if !headerMatch && !queryMatch {
					http.Error(w, "Unauthorized", http.StatusUnauthorized)
					return
				}
			}
		}
		// If token matches (or is empty / public / web route), pass to proxy.
		proxy.ServeHTTP(w, r)
	})

	funnelURL := "https://" + dns
	fmt.Printf("[tsnet] Connected! Funnel URL: %s\n", funnelURL)
	fmt.Printf("[Tailscale] Funnel Ingress active. Proxying to 127.0.0.1:%d\n", port)
	os.Stdout.Sync()

	emitEvent(eventCb, "funnel_ready", funnelURL)
	emitEvent(eventCb, "state", "Verifying")

	// Probe the public Funnel endpoint until it responds HTTP 200 OK, so
	// callers know DNS/TLS/Funnel routing is live. When a token is configured
	// the probe exercises the authenticated /mcp path with the credential in
	// the Authorization header — never in the URL (SEC-08: ?token= query
	// strings leak via logs, referrers, and browser history).
	probeDone := make(chan struct{})
	defer close(probeDone)
	go func() {
		select {
		case <-probeDone:
			return
		case <-runCtx.Done():
			return
		case <-time.After(300 * time.Millisecond):
		}

		probeURL := funnelURL + "/health"
		if goExpectedToken != "" {
			probeURL = funnelURL + "/mcp"
		}
		client := &http.Client{Timeout: 10 * time.Second}
		for attempt := 1; attempt <= 120; attempt++ {
			select {
			case <-probeDone:
				return
			case <-runCtx.Done():
				return
			default:
			}
			req, reqErr := http.NewRequestWithContext(runCtx, http.MethodGet, probeURL, nil)
			if reqErr == nil {
				req.Header.Set("Accept", "application/json")
				if goExpectedToken != "" {
					req.Header.Set("Authorization", "Bearer "+goExpectedToken)
				}
				resp, doErr := client.Do(req)
				if doErr == nil {
					_ = resp.Body.Close()
					if resp.StatusCode == http.StatusOK {
						emitEvent(eventCb, "state", "Verified")
						fmt.Printf("[tsnet] Funnel verified and reachable: %s\n", funnelURL)
						os.Stdout.Sync()
						return
					}
					fmt.Fprintf(os.Stderr, "[tsnet] Funnel probe attempt %d/120 got HTTP %d\n", attempt, resp.StatusCode)
				} else {
					if runCtx.Err() != nil {
						return
					}
					fmt.Fprintf(os.Stderr, "[tsnet] Funnel probe attempt %d/120 error: %v\n", attempt, doErr)
				}
			}
			if attempt < 120 {
				probeSleep := 2500 * time.Millisecond
				if attempt <= 10 {
					probeSleep = 1 * time.Second
				}
				select {
				case <-probeDone:
					return
				case <-runCtx.Done():
					return
				case <-time.After(probeSleep):
				}
			}
		}

		// All verification attempts failed; emit an explicit error unless cancelled.
		select {
		case <-probeDone:
			return
		case <-runCtx.Done():
			return
		default:
			msg := "Tailscale Funnel verification timed out — check HTTPS & Funnel settings in Tailscale Admin Console"
			fmt.Fprintf(os.Stderr, "[tsnet] %s\n", msg)
			emitEvent(eventCb, "error", msg)
		}
	}()

	if err := http.Serve(ln, authMiddleware); err != nil {
		if runCtx.Err() != nil {
			fmt.Fprintf(os.Stderr, "[tsnet] Funnel stopped cleanly\n")
			return
		}
		fmt.Fprintf(os.Stderr, "[tsnet] Error serving HTTP via Funnel: %v\n", err)
		emitEvent(eventCb, "error", err.Error())
		return
	}
}

//export StartTailscaleFunnel
func StartTailscaleFunnel(hostname *C.char, authKey *C.char, targetPort C.int, expectedToken *C.char) {
	// Backwards-compatible entry point: default state dir, no event callback.
	StartTailscaleFunnelEx(hostname, authKey, nil, targetPort, expectedToken, nil)
}

func main() {}
