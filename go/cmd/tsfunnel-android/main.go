package main

import (
	"context"
	"crypto/subtle"
	"encoding/json"
	"errors"
	"flag"
	"fmt"
	"maps"
	"net"
	"net/http"
	"net/http/httputil"
	"net/url"
	"os"
	"os/signal"
	"path/filepath"
	"regexp"
	"strings"
	"sync"
	"syscall"
	"time"

	_ "tailscale.com/feature/androidbin"
	"tailscale.com/ipn/ipnlocal"
	"tailscale.com/ipn/localapi"
	"tailscale.com/tsnet"
	"tailscale.com/tsweb"
)

// Tailscale's ipn/localapi/cert.go has `//go:build !ios && !android`, which
// leaves `/localapi/v0/cert/` unregistered (404) on GOOS=android even though
// `feature/acme` and `LocalBackend.GetCertPEMWithValidity` are compiled in.
// Register the cert endpoints here so tsnet.ListenFunnel can issue Let's Encrypt
// TLS certificates on Android.
func init() {
	localapi.Register("cert/", serveAndroidCert)
	localapi.Register("cert-status/", serveAndroidCertStatus)
}

func serveAndroidCertStatus(h *localapi.Handler, w http.ResponseWriter, r *http.Request) {
	if !h.PermitRead {
		http.Error(w, "cert status access denied", http.StatusForbidden)
		return
	}
	domain, ok := strings.CutPrefix(r.URL.Path, "/localapi/v0/cert-status/")
	if !ok {
		http.Error(w, "internal handler config wired wrong", http.StatusInternalServerError)
		return
	}
	info, err := h.LocalBackend().CertStatus(domain)
	if err != nil {
		http.Error(w, err.Error(), http.StatusInternalServerError)
		return
	}
	w.Header().Set("Content-Type", "application/json")
	_ = json.NewEncoder(w).Encode(info)
}

func serveAndroidCert(h *localapi.Handler, w http.ResponseWriter, r *http.Request) {
	if !h.PermitWrite && !h.PermitCert {
		http.Error(w, "cert access denied", http.StatusForbidden)
		return
	}
	domain, ok := strings.CutPrefix(r.URL.Path, "/localapi/v0/cert/")
	if !ok {
		http.Error(w, "internal handler config wired wrong", http.StatusInternalServerError)
		return
	}
	var minValidity time.Duration
	if minValidityStr := r.URL.Query().Get("min_validity"); minValidityStr != "" {
		var err error
		minValidity, err = time.ParseDuration(minValidityStr)
		if err != nil {
			http.Error(w, fmt.Sprintf("invalid validity parameter: %v", err), http.StatusBadRequest)
			return
		}
	}
	pair, err := h.LocalBackend().GetCertPEMWithValidity(r.Context(), domain, minValidity)
	if err != nil {
		if hs, ok := errors.AsType[tsweb.HTTPStatuser](err); ok {
			resp := hs.HTTPStatus()
			maps.Copy(w.Header(), resp.Header)
			http.Error(w, resp.Msg, resp.Code)
			return
		}
		http.Error(w, fmt.Sprint(err), http.StatusInternalServerError)
		return
	}
	serveAndroidKeyPair(w, r, pair)
}

func serveAndroidKeyPair(w http.ResponseWriter, r *http.Request, p *ipnlocal.TLSCertKeyPair) {
	w.Header().Set("Content-Type", "text/plain")
	switch r.URL.Query().Get("type") {
	case "", "crt", "cert":
		_, _ = w.Write(p.CertPEM)
	case "key":
		_, _ = w.Write(p.KeyPEM)
	case "pair":
		_, _ = w.Write(p.KeyPEM)
		_, _ = w.Write(p.CertPEM)
	default:
		http.Error(w, `invalid type; want "cert" (default), "key", or "pair"`, http.StatusBadRequest)
	}
}

type eventMsg struct {
	Kind  string `json:"kind"`
	Value string `json:"value"`
}

var (
	emitMu  sync.Mutex
	urlRe   = regexp.MustCompile(`https://login\.tailscale\.com/\S+`)
)

func emit(kind, value string) {
	emitMu.Lock()
	defer emitMu.Unlock()
	enc := json.NewEncoder(os.Stdout)
	_ = enc.Encode(eventMsg{Kind: kind, Value: value})
	_ = os.Stdout.Sync()
}

func sanitizeHostname(raw string) string {
	raw = strings.TrimSpace(strings.ToLower(raw))
	if raw == "" {
		raw = "rhm-android"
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

func configureAndroidNetwork() {
	// Android 14+ stores updated root CAs under /apex/com.android.conscrypt/cacerts.
	if os.Getenv("SSL_CERT_DIR") == "" {
		if info, err := os.Stat("/apex/com.android.conscrypt/cacerts"); err == nil && info.IsDir() {
			_ = os.Setenv("SSL_CERT_DIR", "/apex/com.android.conscrypt/cacerts")
		}
	}

	// Android has no /etc/resolv.conf, so Go's pure-Go resolver (CGO_ENABLED=0)
	// defaults to [::1]:53 / 127.0.0.1:53 and fails to resolve ACME (Let's Encrypt)
	// and Tailscale endpoints. Wire net.DefaultResolver to system DNS + public fallbacks.
	var servers []string
	seen := make(map[string]bool)
	addServer := func(raw string) {
		raw = strings.TrimSpace(raw)
		if raw == "" {
			return
		}
		if _, _, err := net.SplitHostPort(raw); err != nil {
			raw = net.JoinHostPort(raw, "53")
		}
		if !seen[raw] {
			seen[raw] = true
			servers = append(servers, raw)
		}
	}
	if envDNS := os.Getenv("RHM_ANDROID_DNS"); envDNS != "" {
		for _, part := range strings.Split(envDNS, ",") {
			addServer(part)
		}
	}
	addServer("8.8.8.8:53")
	addServer("1.1.1.1:53")
	addServer("8.8.4.4:53")

	fmt.Fprintf(os.Stderr, "[tsnet] Configured Android DNS resolvers: %s\n", strings.Join(servers, ", "))
	net.DefaultResolver = &net.Resolver{
		PreferGo: true,
		Dial: func(ctx context.Context, network, _ string) (net.Conn, error) {
			d := net.Dialer{Timeout: 4 * time.Second}
			var lastErr error
			for _, srv := range servers {
				conn, err := d.DialContext(ctx, network, srv)
				if err == nil {
					return conn, nil
				}
				lastErr = err
			}
			return nil, lastErr
		},
	}
}

func main() {
	configureAndroidNetwork()

	hostnameFlag := flag.String("hostname", "rhm-android", "Tailscale hostname")
	authKeyFlag := flag.String("auth-key", "", "Optional Tailscale auth key")
	stateDirFlag := flag.String("state-dir", "./.tsnet-state", "tsnet state directory")
	portFlag := flag.Int("port", 18096, "Local MCP server port")
	flag.Parse()

	goHostname := sanitizeHostname(*hostnameFlag)
	goAuthKey := strings.TrimSpace(*authKeyFlag)
	goExpectedToken := strings.TrimSpace(os.Getenv("RHM_TS_TOKEN"))
	port := *portFlag

	absStateDir, err := filepath.Abs(strings.TrimSpace(*stateDirFlag))
	if err != nil {
		absStateDir = *stateDirFlag
	}
	if err := os.MkdirAll(absStateDir, 0700); err != nil {
		emit("error", fmt.Sprintf("failed to create state dir %s: %v", absStateDir, err))
		os.Exit(1)
	}

	s := &tsnet.Server{
		Hostname:  goHostname,
		AuthKey:   goAuthKey,
		Ephemeral: false,
		Dir:       absStateDir,
		UserLogf: func(format string, args ...any) {
			msg := fmt.Sprintf(format, args...)
			fmt.Fprintf(os.Stderr, "[tsnet] %s\n", msg)
			if u := urlRe.FindString(msg); u != "" {
				emit("auth_url", strings.TrimRight(u, ".,;)"))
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

	sigCh := make(chan os.Signal, 1)
	signal.Notify(sigCh, syscall.SIGTERM, syscall.SIGINT)
	go func() {
		<-sigCh
		_ = s.Close()
		os.Exit(0)
	}()
	defer s.Close()

	emit("state", "Starting")
	if err := s.Start(); err != nil {
		emit("error", err.Error())
		os.Exit(1)
	}

	// Poll LocalClient status rapidly so the Tailscale AuthURL opens right away.
	stopPoll := make(chan struct{})
	var dnsMu sync.Mutex
	var resolvedDNS string

	go func() {
		lc, err := s.LocalClient()
		if err != nil {
			emit("error", err.Error())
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
			if err == nil {
				if st.BackendState != "" && st.BackendState != lastState {
					lastState = st.BackendState
					emit("state", st.BackendState)
				}
				if st.AuthURL != "" && st.AuthURL != lastAuthURL {
					lastAuthURL = st.AuthURL
					emit("auth_url", st.AuthURL)
				}
				if st.Self != nil && st.Self.DNSName != "" {
					dns := strings.TrimSuffix(st.Self.DNSName, ".")
					dnsMu.Lock()
					resolvedDNS = dns
					dnsMu.Unlock()
				}
			}
			if i < 40 {
				time.Sleep(300 * time.Millisecond)
			} else {
				time.Sleep(2 * time.Second)
			}
		}
	}()

	// ListenFunnel internally brings tsnet Up, waits for login if needed,
	// and enables Tailscale Funnel on :443. On brand-new Tailscale accounts
	// HTTPS Certificates and/or Funnel are disabled by default — instead of
	// aborting with a red error, guide the user straight to the Tailscale
	// admin page and keep polling until they click Enable.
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
				emit("state", "NeedsHTTPS")
				if actionURL == "" {
					actionURL = "https://login.tailscale.com/admin/dns"
				}
			} else {
				emit("state", "NeedsFunnel")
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
				emit("auth_url", actionURL)
			}
			time.Sleep(3 * time.Second)
			continue
		}

		close(stopPoll)
		if u := urlRe.FindString(errMsg); u != "" {
			emit("auth_url", strings.TrimRight(u, ".,;)"))
		}
		emit("error", errMsg)
		os.Exit(1)
	}

	// Ensure we know our MagicDNS hostname before reporting funnel_ready.
	dns := ""
	dnsMu.Lock()
	dns = resolvedDNS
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
		emit("error", "Tailscale Funnel active but DNSName unavailable")
		os.Exit(1)
	}

	// Pre-provision the Let's Encrypt TLS certificate before advertising funnel_ready
	// so the first browser/client HTTPS request does not time out with ERR_SSL_PROTOCOL_ERROR.
	if lc, lcErr := s.LocalClient(); lcErr == nil {
		emit("state", "Provisioning TLS cert...")
		var certErr error
		for attempt := 1; attempt <= 3; attempt++ {
			certCtx, certCancel := context.WithTimeout(context.Background(), 45*time.Second)
			_, _, certErr = lc.CertPair(certCtx, dns)
			certCancel()
			if certErr == nil {
				emit("state", "TLS cert ready")
				fmt.Fprintf(os.Stderr, "[tsnet] TLS certificate ready for %s\n", dns)
				break
			}
			fmt.Fprintf(os.Stderr, "[tsnet] CertPair attempt %d/3 for %s failed: %v\n", attempt, dns, certErr)
			if attempt < 3 {
				emit("state", fmt.Sprintf("TLS cert retry %d/3...", attempt+1))
				time.Sleep(3 * time.Second)
			}
		}
		if certErr != nil {
			emit("state", fmt.Sprintf("TLS cert warning: %v", certErr))
		}
	}

	emit("funnel_ready", "https://"+dns)

	target := &url.URL{
		Scheme: "http",
		Host:   fmt.Sprintf("127.0.0.1:%d", port),
	}
	proxy := httputil.NewSingleHostReverseProxy(target)
	proxy.FlushInterval = -1

	authMiddleware := http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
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
		proxy.ServeHTTP(w, r)
	})

	if err := http.Serve(ln, authMiddleware); err != nil {
		emit("error", err.Error())
		os.Exit(1)
	}
}
