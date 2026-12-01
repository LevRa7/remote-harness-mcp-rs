package main

import "C"
import (
	"context"
	"crypto/subtle"
	"fmt"
	"log"
	"net/http"
	"net/http/httputil"
	"net/url"
	"os"
	"path/filepath"
	"strings"
	"time"

	"tailscale.com/tsnet"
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

//export StartTailscaleFunnel
func StartTailscaleFunnel(hostname *C.char, authKey *C.char, targetPort C.int, expectedToken *C.char) {
	goHostname := sanitizeHostname(C.GoString(hostname))
	goAuthKey := C.GoString(authKey)
	goExpectedToken := C.GoString(expectedToken)
	port := int(targetPort)

	fmt.Fprintf(os.Stderr, "[tsnet] StartTailscaleFunnel entered (hostname=%s, target_port=%d, has_auth_key=%v)\n", goHostname, port, goAuthKey != "")

	stateDir, err := filepath.Abs("./.tsnet-state")
	if err != nil {
		stateDir = "./.tsnet-state"
	}
	if err := os.MkdirAll(stateDir, 0700); err != nil {
		fmt.Fprintf(os.Stderr, "[tsnet] failed to create state dir %s: %v\n", stateDir, err)
		return
	}
	fmt.Fprintf(os.Stderr, "[tsnet] state dir: %s\n", stateDir)

	s := &tsnet.Server{
		Hostname:  goHostname,
		AuthKey:   goAuthKey,
		Ephemeral: false,
		Dir:       stateDir,
		UserLogf: func(format string, args ...any) {
			fmt.Fprintf(os.Stderr, "[tsnet] "+format+"\n", args...)
		},
		Logf: func(format string, args ...any) {
			msg := fmt.Sprintf(format, args...)
			if strings.Contains(msg, "login.tailscale.com") ||
				strings.Contains(msg, "AuthURL") ||
				strings.Contains(msg, "NeedsLogin") ||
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
		return
	}
	fmt.Fprintf(os.Stderr, "[tsnet] server started, waiting for Tailscale auth/state...\n")

	// Poll LocalClient status to print AuthURL or active DNSName promptly
	go func() {
		lc, err := s.LocalClient()
		if err != nil {
			fmt.Fprintf(os.Stderr, "[tsnet] LocalClient error: %v\n", err)
			return
		}
		lastAuthURL := ""
		lastState := ""
		for {
			ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
			st, err := lc.StatusWithoutPeers(ctx)
			cancel()
			if err != nil {
				fmt.Fprintf(os.Stderr, "[tsnet] status error: %v\n", err)
				time.Sleep(2 * time.Second)
				continue
			}
			if st.BackendState != lastState {
				lastState = st.BackendState
				fmt.Fprintf(os.Stderr, "[tsnet] state: %s\n", st.BackendState)
			}
			if st.AuthURL != "" && st.AuthURL != lastAuthURL {
				lastAuthURL = st.AuthURL
				fmt.Printf("\n==================================================\n")
				fmt.Printf("Tailscale Authorization URL:\n%s\n", st.AuthURL)
				fmt.Printf("==================================================\n\n")
				os.Stdout.Sync()
			}
			if st.BackendState == "Running" {
				if st.Self != nil && st.Self.DNSName != "" {
					dns := strings.TrimSuffix(st.Self.DNSName, ".")
					fmt.Printf("[tsnet] Connected! Funnel URL: https://%s\n", dns)
					os.Stdout.Sync()
				}
				return
			}
			time.Sleep(2 * time.Second)
		}
	}()

	// Funnel always uses port 443 externally
	ln, err := s.ListenFunnel("tcp", ":443")
	if err != nil {
		log.Fatalf("[tsnet] Error starting ListenFunnel: %v", err)
	}
	fmt.Printf("[Tailscale] Funnel Ingress active. Proxying to 127.0.0.1:%d\n", port)
	os.Stdout.Sync()

	// Proxy to local Rust MCP server (FlushInterval=-1 keeps SSE streams unbuffered)
	target := &url.URL{
		Scheme: "http",
		Host:   fmt.Sprintf("127.0.0.1:%d", port),
	}
	proxy := httputil.NewSingleHostReverseProxy(target)
	proxy.FlushInterval = -1

	// Middleware to check Authorization header
	authMiddleware := http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if goExpectedToken != "" {
			authHeader := r.Header.Get("Authorization")
			expectedHeader := "Bearer " + goExpectedToken

			// Use constant-time comparison to prevent timing attacks
			if subtle.ConstantTimeCompare([]byte(authHeader), []byte(expectedHeader)) != 1 {
				http.Error(w, "Unauthorized", http.StatusUnauthorized)
				return
			}
		}
		// If token matches (or is empty), pass to proxy
		proxy.ServeHTTP(w, r)
	})

	if err := http.Serve(ln, authMiddleware); err != nil {
		log.Fatalf("[tsnet] Error serving HTTP via Funnel: %v", err)
	}
}

func main() {}
