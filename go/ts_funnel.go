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
	urlRe  = regexp.MustCompile(`https://login\.tailscale\.com/\S+`)
)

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

	fmt.Fprintf(os.Stderr, "[tsnet] StartTailscaleFunnelEx entered (hostname=%s, target_port=%d, has_auth_key=%v)\n", goHostname, port, goAuthKey != "")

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

	s := &tsnet.Server{
		Hostname:  goHostname,
		AuthKey:   goAuthKey,
		Ephemeral: false,
		Dir:       absStateDir,
		UserLogf: func(format string, args ...any) {
			msg := fmt.Sprintf(format, args...)
			fmt.Fprintf(os.Stderr, "[tsnet] %s\n", msg)
			if u := urlRe.FindString(msg); u != "" {
				emitEvent(eventCb, "auth_url", strings.TrimRight(u, ".,;)"))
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
	defer s.Close()

	if err := s.Start(); err != nil {
		fmt.Fprintf(os.Stderr, "[tsnet] s.Start() failed: %v\n", err)
		emitEvent(eventCb, "error", err.Error())
		return
	}
	fmt.Fprintf(os.Stderr, "[tsnet] server started, waiting for Tailscale auth/state...\n")

	// Poll LocalClient status to report AuthURL, BackendState, and capture DNSName.
	stopPoll := make(chan struct{})
	var dnsMu sync.Mutex
	var resolvedDNS string

	go func() {
		lc, err := s.LocalClient()
		if err != nil {
			fmt.Fprintf(os.Stderr, "[tsnet] LocalClient error: %v\n", err)
			emitEvent(eventCb, "error", err.Error())
			return
		}
		lastAuthURL := ""
		lastState := ""
		for i := 0; ; i++ {
			select {
			case <-stopPoll:
				return
			default:
			}
			ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
			st, err := lc.StatusWithoutPeers(ctx)
			cancel()
			if err != nil {
				fmt.Fprintf(os.Stderr, "[tsnet] status error: %v\n", err)
				time.Sleep(2 * time.Second)
				continue
			}
			if st.BackendState != "" && st.BackendState != lastState {
				lastState = st.BackendState
				fmt.Fprintf(os.Stderr, "[tsnet] state: %s\n", st.BackendState)
				emitEvent(eventCb, "state", st.BackendState)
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
			if i < 40 {
				time.Sleep(300 * time.Millisecond)
			} else {
				time.Sleep(2 * time.Second)
			}
		}
	}()

	// ListenFunnel internally brings tsnet Up, waits for login if needed,
	// and enables Tailscale Funnel on :443. On accounts where HTTPS Certificates
	// and/or Funnel are not yet enabled, guide the user to the Tailscale admin
	// page and keep polling until they enable it.
	var ln net.Listener
	lastActionURL := ""
	for {
		var err error
		ln, err = s.ListenFunnel("tcp", ":443")
		if err == nil {
			break
		}
		errMsg := err.Error()
		lower := strings.ToLower(errMsg)
		fmt.Fprintf(os.Stderr, "[tsnet] ListenFunnel error: %s\n", errMsg)

		isHTTPSMissing := strings.Contains(lower, "https must be enabled") ||
			strings.Contains(lower, "tailscale.com/s/https") ||
			strings.Contains(lower, "https is not enabled")
		isFunnelMissing := strings.Contains(lower, "funnel not available") ||
			strings.Contains(lower, "funnel is not enabled") ||
			strings.Contains(lower, "node does not have the funnel") ||
			strings.Contains(lower, "enable funnel")

		if isHTTPSMissing || isFunnelMissing {
			actionURL := strings.TrimRight(urlRe.FindString(errMsg), ".,;)")
			if isHTTPSMissing {
				emitEvent(eventCb, "state", "NeedsHTTPS")
				if actionURL == "" {
					actionURL = "https://login.tailscale.com/admin/dns"
				}
			} else {
				emitEvent(eventCb, "state", "NeedsFunnel")
				if actionURL == "" {
					if lc, lcErr := s.LocalClient(); lcErr == nil {
						ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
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
			time.Sleep(3 * time.Second)
			continue
		}

		close(stopPoll)
		if u := urlRe.FindString(errMsg); u != "" {
			emitEvent(eventCb, "auth_url", strings.TrimRight(u, ".,;)"))
		}
		emitEvent(eventCb, "error", errMsg)
		return
	}

	// Ensure we know our MagicDNS hostname before reporting funnel_ready.
	dnsMu.Lock()
	dns := resolvedDNS
	dnsMu.Unlock()
	if dns == "" {
		if lc, lcErr := s.LocalClient(); lcErr == nil {
			ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
			if st, stErr := lc.StatusWithoutPeers(ctx); stErr == nil && st.Self != nil {
				dns = strings.TrimSuffix(st.Self.DNSName, ".")
			}
			cancel()
		}
	}
	close(stopPoll)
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
			certCtx, certCancel := context.WithTimeout(context.Background(), 45*time.Second)
			_, _, certErr = lc.CertPair(certCtx, dns)
			certCancel()
			if certErr == nil {
				emitEvent(eventCb, "state", "TLS cert ready")
				fmt.Fprintf(os.Stderr, "[tsnet] TLS certificate ready for %s\n", dns)
				break
			}
			fmt.Fprintf(os.Stderr, "[tsnet] CertPair attempt %d/3 for %s failed: %v\n", attempt, dns, certErr)
			if attempt < 3 {
				emitEvent(eventCb, "state", fmt.Sprintf("TLS cert retry %d/3...", attempt+1))
				time.Sleep(3 * time.Second)
			}
		}
		if certErr != nil {
			emitEvent(eventCb, "state", fmt.Sprintf("TLS cert warning: %v", certErr))
		}
	}

	// Proxy to local Rust MCP server (FlushInterval=-1 keeps SSE streams unbuffered).
	target := &url.URL{
		Scheme: "http",
		Host:   fmt.Sprintf("127.0.0.1:%d", port),
	}
	proxy := httputil.NewSingleHostReverseProxy(target)
	proxy.FlushInterval = -1

	// Middleware to check Authorization header or ?token= query param.
	// Public health endpoints (/ and /health) and public shares (/share/) remain accessible.
	authMiddleware := http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if strings.HasPrefix(r.URL.Path, "/local/") {
			http.Error(w, "Forbidden", http.StatusForbidden)
			return
		}
		if goExpectedToken != "" && r.URL.Path != "/health" && r.URL.Path != "/" && !strings.HasPrefix(r.URL.Path, "/share/") {
			authHeader := r.Header.Get("Authorization")
			expectedHeader := "Bearer " + goExpectedToken
			queryToken := r.URL.Query().Get("token")

			headerMatch := subtle.ConstantTimeCompare([]byte(authHeader), []byte(expectedHeader)) == 1
			queryMatch := subtle.ConstantTimeCompare([]byte(queryToken), []byte(goExpectedToken)) == 1
			if !headerMatch && !queryMatch {
				http.Error(w, "Unauthorized", http.StatusUnauthorized)
				return
			}
		}
		// If token matches (or is empty / public health route), pass to proxy.
		proxy.ServeHTTP(w, r)
	})

	funnelURL := "https://" + dns
	fmt.Printf("[tsnet] Connected! Funnel URL: %s\n", funnelURL)
	fmt.Printf("[Tailscale] Funnel Ingress active. Proxying to 127.0.0.1:%d\n", port)
	os.Stdout.Sync()

	emitEvent(eventCb, "funnel_ready", funnelURL)
	emitEvent(eventCb, "state", "Verifying")

	// Probe the public Funnel endpoint (with token when configured) until it
	// responds HTTP 200 OK, so callers know DNS/TLS/Funnel routing is live.
	probeDone := make(chan struct{})
	defer close(probeDone)
	go func() {
		select {
		case <-probeDone:
			return
		case <-time.After(1 * time.Second):
		}

		probeURL := funnelURL + "/health"
		if goExpectedToken != "" {
			probeURL = funnelURL + "/mcp?token=" + url.QueryEscape(goExpectedToken)
		}
		client := &http.Client{Timeout: 10 * time.Second}
		for attempt := 1; attempt <= 120; attempt++ {
			req, reqErr := http.NewRequest(http.MethodGet, probeURL, nil)
			if reqErr == nil {
				req.Header.Set("Accept", "application/json")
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
					fmt.Fprintf(os.Stderr, "[tsnet] Funnel probe attempt %d/120 error: %v\n", attempt, doErr)
				}
			}
			if attempt < 120 {
				select {
				case <-probeDone:
					return
				case <-time.After(5 * time.Second):
				}
			}
		}
	}()

	if err := http.Serve(ln, authMiddleware); err != nil {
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
