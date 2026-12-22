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
	"errors"
	"fmt"
	"net"
	"net/http"
	"os"
	"path/filepath"
	"regexp"
	"runtime"
	"strings"
	"sync"
	"sync/atomic"
	"time"
	"unsafe"

	"rhm-funnel/internal/funnelproxy"
	"tailscale.com/ipn/ipnstate"
	"tailscale.com/tsnet"
)

const (
	funnelWatchdogInterval           = 30 * time.Second
	funnelWatchdogQueryTimeout       = 5 * time.Second
	funnelWatchdogUnhealthyThreshold = 2
	funnelShutdownTimeout            = 5 * time.Second
)

var (
	emitMu sync.Mutex
	urlRe  = regexp.MustCompile(`https://(?:login\.)?tailscale\.com/\S+`)

	activeMu       sync.Mutex
	activeCancel   context.CancelFunc
	activeServer   *tsnet.Server
	activeListener net.Listener
	activeDone     chan struct{}
	funnelHealthy  atomic.Bool
	stopEpoch      atomic.Uint64
)

type statusClient interface {
	StatusWithoutPeers(ctx context.Context) (*ipnstate.Status, error)
}

type funnelWatchdogState struct {
	threshold           int
	healthy             bool
	consecutiveFailures int
	lastBackendState    string
	lastOnline          bool
}

func newFunnelWatchdogState(threshold int) *funnelWatchdogState {
	if threshold <= 0 {
		threshold = funnelWatchdogUnhealthyThreshold
	}
	return &funnelWatchdogState{
		threshold:        threshold,
		healthy:          true,
		lastBackendState: "Running",
		lastOnline:       true,
	}
}

func (w *funnelWatchdogState) evaluate(backendState string, selfPresent, online bool, queryErr error) (healthy, stateChanged, shouldRestart bool, detail string) {
	isHealthy := false
	switch {
	case queryErr != nil:
		detail = fmt.Sprintf("StatusWithoutPeers error: %v", queryErr)
	case backendState != "Running":
		detail = fmt.Sprintf("BackendState=%q (expected \"Running\")", backendState)
	case !selfPresent:
		detail = "Self status unavailable"
	case !online:
		detail = "Self.Online=false"
	default:
		isHealthy = true
		detail = "BackendState=Running, Online=true"
	}

	transitioned := w.healthy != isHealthy || w.lastBackendState != backendState || w.lastOnline != online
	w.lastBackendState = backendState
	w.lastOnline = online

	if isHealthy {
		wasUnhealthy := !w.healthy || w.consecutiveFailures > 0
		w.consecutiveFailures = 0
		w.healthy = true
		return true, transitioned || wasUnhealthy, false, detail
	}

	w.consecutiveFailures++
	w.healthy = false
	shouldRestart = w.consecutiveFailures >= w.threshold
	return false, transitioned, shouldRestart, detail
}

// startFunnelWatchdog monitors tsnet connectivity after Funnel is active so
// post-sleep / Wi-Fi drop states are surfaced promptly and trigger clean
// listener teardown for Rust supervisor recovery.
func startFunnelWatchdog(
	ctx context.Context,
	lc statusClient,
	cancelFunnel context.CancelFunc,
	eventCb C.rhm_ts_event_cb,
	wg *sync.WaitGroup,
) {
	wg.Add(1)
	go func() {
		defer wg.Done()
		ticker := time.NewTicker(funnelWatchdogInterval)
		defer ticker.Stop()

		state := newFunnelWatchdogState(funnelWatchdogUnhealthyThreshold)
		for {
			select {
			case <-ctx.Done():
				return
			case <-ticker.C:
			}

			if ctx.Err() != nil {
				return
			}

			queryCtx, queryCancel := context.WithTimeout(ctx, funnelWatchdogQueryTimeout)
			st, err := lc.StatusWithoutPeers(queryCtx)
			queryCancel()

			if ctx.Err() != nil {
				return
			}

			var backendState string
			var selfPresent, online bool
			if st != nil {
				backendState = st.BackendState
				if st.Self != nil {
					selfPresent = true
					online = st.Self.Online
				}
			}

			healthy, stateChanged, shouldRestart, detail := state.evaluate(backendState, selfPresent, online, err)
			if healthy {
				funnelHealthy.Store(true)
				if stateChanged {
					fmt.Fprintf(os.Stderr, "[tsnet-watchdog] Funnel liveness recovered (%s)\n", detail)
					emitEvent(eventCb, "state", "Verified")
				}
				continue
			}

			funnelHealthy.Store(false)
			if stateChanged {
				fmt.Fprintf(os.Stderr, "[tsnet-watchdog] Funnel state degraded (streak=%d/%d): %s\n", state.consecutiveFailures, state.threshold, detail)
				emitEvent(eventCb, "state", "Reconnecting")
			} else {
				fmt.Fprintf(os.Stderr, "[tsnet-watchdog] Funnel still unhealthy (streak=%d/%d): %s\n", state.consecutiveFailures, state.threshold, detail)
			}

			if shouldRestart {
				fmt.Fprintf(os.Stderr, "[tsnet-watchdog] Funnel unhealthy for %d consecutive checks (%s); closing listener for supervisor restart\n", state.consecutiveFailures, detail)
				cancelFunnel()
				return
			}
		}
	}()
}

func extractTailscaleURL(s string) string {
	u := urlRe.FindString(s)
	if u == "" {
		return ""
	}
	return strings.TrimRight(u, ".,;)]\"'")
}

//export IsTailscaleFunnelHealthy
func IsTailscaleFunnelHealthy() C.int {
	if funnelHealthy.Load() {
		return 1
	}
	return 0
}

//export StopTailscaleFunnel
func StopTailscaleFunnel() {
	funnelHealthy.Store(false)
	stopEpoch.Add(1)

	activeMu.Lock()
	cancel := activeCancel
	srv := activeServer
	ln := activeListener
	done := activeDone
	activeCancel = nil
	activeServer = nil
	activeListener = nil
	activeDone = nil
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
	// Wait for the previous StartTailscaleFunnelEx invocation to finish its
	// deferred teardown (s.Close, watchdog/closer wait) so a rapid restart
	// cannot race with tsnet cleanup on the same .tsnet-state directory.
	if done != nil {
		select {
		case <-done:
		case <-time.After(funnelShutdownTimeout):
			fmt.Fprintf(os.Stderr, "[tsnet] timed out waiting for previous funnel shutdown (%s)\n", funnelShutdownTimeout)
		}
	}
}

func resolveStateDir(raw string) (string, error) {
	raw = strings.TrimSpace(raw)
	if raw == "" {
		if runtime.GOOS == "darwin" {
			if cfgDir, err := os.UserConfigDir(); err == nil && strings.TrimSpace(cfgDir) != "" {
				raw = filepath.Join(cfgDir, "remote-harness-mcp", ".tsnet-state")
			}
		}
		if raw == "" {
			raw = "./.tsnet-state"
		}
	}
	absStateDir, err := filepath.Abs(raw)
	if err != nil {
		absStateDir = raw
	}
	if err := os.MkdirAll(absStateDir, 0700); err != nil {
		if runtime.GOOS == "darwin" {
			if cfgDir, cfgErr := os.UserConfigDir(); cfgErr == nil && strings.TrimSpace(cfgDir) != "" {
				fallback := filepath.Join(cfgDir, "remote-harness-mcp", ".tsnet-state")
				if mkErr := os.MkdirAll(fallback, 0700); mkErr == nil {
					fmt.Fprintf(os.Stderr, "[tsnet] state dir %s not writable (%v); using %s\n", absStateDir, err, fallback)
					return fallback, nil
				}
			}
		}
		return "", err
	}
	return absStateDir, nil
}

func cleanupStaleSocket(stateDir string) {
	for _, name := range []string{"tailscaled.sock", "tailscaled.sock.lock"} {
		p := filepath.Join(stateDir, name)
		if info, err := os.Lstat(p); err == nil && !info.IsDir() {
			if remErr := os.Remove(p); remErr == nil {
				fmt.Fprintf(os.Stderr, "[tsnet] removed stale socket artifact: %s\n", p)
			}
		}
	}
}

//export LogoutTailscaleFunnel
func LogoutTailscaleFunnel(stateDir *C.char, eventCb C.rhm_ts_event_cb) C.int {
	// Best-effort remote node logout if a server is currently active.
	activeMu.Lock()
	srv := activeServer
	activeMu.Unlock()
	if srv != nil {
		if lc, err := srv.LocalClient(); err == nil {
			ctx, cancel := context.WithTimeout(context.Background(), 3*time.Second)
			if err := lc.Logout(ctx); err != nil {
				fmt.Fprintf(os.Stderr, "[tsnet] LocalClient.Logout warning: %v\n", err)
			} else {
				fmt.Fprintf(os.Stderr, "[tsnet] LocalClient.Logout completed\n")
			}
			cancel()
		}
	}

	StopTailscaleFunnel()

	rawStateDir := ""
	if stateDir != nil {
		rawStateDir = strings.TrimSpace(C.GoString(stateDir))
	}
	if rawStateDir == "" {
		if runtime.GOOS == "darwin" {
			if cfgDir, err := os.UserConfigDir(); err == nil && strings.TrimSpace(cfgDir) != "" {
				rawStateDir = filepath.Join(cfgDir, "remote-harness-mcp", ".tsnet-state")
			}
		}
		if rawStateDir == "" {
			rawStateDir = "./.tsnet-state"
		}
	}
	absStateDir, err := filepath.Abs(rawStateDir)
	if err != nil {
		absStateDir = rawStateDir
	}
	if absStateDir != "" && absStateDir != "/" && absStateDir != "." {
		if err := os.RemoveAll(absStateDir); err != nil {
			fmt.Fprintf(os.Stderr, "[tsnet] failed to clear state dir %s: %v\n", absStateDir, err)
			emitEvent(eventCb, "error", fmt.Sprintf("failed to clear Tailscale state: %v", err))
			return 0
		}
		fmt.Fprintf(os.Stderr, "[tsnet] cleared Tailscale state dir: %s\n", absStateDir)
	}
	emitEvent(eventCb, "auth_url", "")
	emitEvent(eventCb, "state", "LoggedOut")
	return 1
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

	// done is published as activeDone once this invocation registers below and is
	// closed by the defer at the end of this function's teardown. Because it is
	// deferred first, it closes last: after s.Close() and the watchdog/closer
	// Wait calls have completed, letting StopTailscaleFunnel serialize restarts.
	done := make(chan struct{})
	defer close(done)

	// SEC-08: rhm-node bridges --strict-header-auth into this process's
	// environment as RHM_STRICT_HEADER_AUTH before spawning the Funnel helper;
	// honor it here so the public Funnel endpoint rejects ?token= query
	// credentials even before they reach the local Rust server.
	strictHeaderAuth := funnelproxy.EnvTruthy("RHM_STRICT_HEADER_AUTH")

	fmt.Fprintf(os.Stderr, "[tsnet] StartTailscaleFunnelEx entered (hostname=%s, target_port=%d, has_auth_key=%v, strict_header_auth=%v)\n", goHostname, port, goAuthKey != "", strictHeaderAuth)

	// Resolve the state directory: an explicit value wins, otherwise fall back
	// to a macOS-safe Application Support dir or ./.tsnet-state.
	rawStateDir := ""
	if stateDir != nil {
		rawStateDir = strings.TrimSpace(C.GoString(stateDir))
	}
	absStateDir, err := resolveStateDir(rawStateDir)
	if err != nil {
		fmt.Fprintf(os.Stderr, "[tsnet] failed to create state dir %s: %v\n", rawStateDir, err)
		emitEvent(eventCb, "error", fmt.Sprintf("failed to create Tailscale state dir: %v", err))
		return
	}
	fmt.Fprintf(os.Stderr, "[tsnet] state dir: %s (goos=%s goarch=%s)\n", absStateDir, runtime.GOOS, runtime.GOARCH)

	// Cleanly stop any previously active in-process funnel before starting a new one.
	StopTailscaleFunnel()
	cleanupStaleSocket(absStateDir)
	startEpoch := stopEpoch.Load()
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
			lower := strings.ToLower(msg)
			if strings.Contains(lower, "login.tailscale.com") ||
				strings.Contains(lower, "authurl") ||
				strings.Contains(lower, "needslogin") ||
				strings.Contains(lower, "cert") ||
				strings.Contains(lower, "acme") ||
				strings.Contains(lower, "tls") ||
				strings.Contains(lower, "funnel") ||
				strings.Contains(lower, "error") ||
				strings.Contains(lower, "fail") ||
				strings.Contains(lower, "denied") ||
				strings.Contains(lower, "permission") ||
				strings.Contains(lower, "socket") ||
				strings.Contains(lower, "bind") ||
				strings.Contains(lower, "timeout") ||
				strings.Contains(lower, "refused") ||
				strings.Contains(lower, "darwin") ||
				strings.Contains(lower, "control") {
				fmt.Fprintf(os.Stderr, "[tsnet-debug] %s\n", msg)
			}
		},
	}

	activeMu.Lock()
	if stopEpoch.Load() != startEpoch {
		activeMu.Unlock()
		runCancel()
		return
	}
	activeCancel = runCancel
	activeServer = s
	activeListener = nil
	activeDone = done
	activeMu.Unlock()

	defer func() {
		funnelHealthy.Store(false)
		runCancel()
		activeMu.Lock()
		if activeServer == s {
			activeCancel = nil
			activeServer = nil
			activeListener = nil
			activeDone = nil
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
	// Emit a diagnostic hint if startup stalls without transitioning (e.g. macOS Local Network
	// permission or network/VPN blocking controlplane).
	upDone := make(chan struct{})
	go func() {
		select {
		case <-upDone:
		case <-runCtx.Done():
		case <-time.After(25 * time.Second):
			hint := "Tailscale is taking longer than expected to connect. Check internet/VPN or try signing out of Tailscale."
			if runtime.GOOS == "darwin" {
				hint = "Tailscale is taking longer than expected on macOS. Check System Settings -> Privacy & Security -> Local Network for Remote Harness MCP, or try signing out of Tailscale."
			}
			fmt.Fprintf(os.Stderr, "[tsnet] startup stall hint: %s\n", hint)
			emitEvent(eventCb, "error", hint)
		}
	}()
	upSt, upErr := s.Up(runCtx)
	close(upDone)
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
			strings.Contains(lowerNoURL, "magicdns must be enabled")
		isFunnelMissing := strings.Contains(lowerNoURL, "funnel not available") ||
			strings.Contains(lowerNoURL, "funnel is not enabled") ||
			strings.Contains(lowerNoURL, "node does not have the funnel") ||
			strings.Contains(lowerNoURL, "enable funnel") ||
			strings.Contains(lowerNoURL, "nodeattr")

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

	// Hardened reverse proxy + auth middleware to local Rust MCP server.
	authMiddleware := funnelproxy.NewHandler(port, goExpectedToken, strictHeaderAuth)
	httpSrv := funnelproxy.NewServer(authMiddleware)
	var closerWg sync.WaitGroup
	closerWg.Add(1)
	go func() {
		defer closerWg.Done()
		<-runCtx.Done()
		_ = httpSrv.Close()
	}()
	defer func() {
		runCancel()
		closerWg.Wait()
	}()

	// Spawn a lightweight liveness watchdog tied to the funnel context so
	// post-sleep / network-switch outages are detected and recovered cleanly.
	watchdogCtx, watchdogCancel := context.WithCancel(runCtx)
	var watchdogWg sync.WaitGroup
	defer func() {
		watchdogCancel()
		watchdogWg.Wait()
	}()
	if lc, lcErr := s.LocalClient(); lcErr == nil {
		startFunnelWatchdog(watchdogCtx, lc, runCancel, eventCb, &watchdogWg)
	} else {
		fmt.Fprintf(os.Stderr, "[tsnet-watchdog] failed to acquire LocalClient for liveness watchdog: %v\n", lcErr)
	}

	funnelURL := "https://" + dns
	fmt.Printf("[tsnet] Connected! Funnel URL: %s\n", funnelURL)
	fmt.Printf("[Tailscale] Funnel Ingress active. Proxying to 127.0.0.1:%d\n", port)
	os.Stdout.Sync()

	// Start serving BEFORE launching the /health probe so incoming probe
	// requests never hit an unserviced listener, and track funnelHealthy
	// strictly around the active Serve lifetime.
	serveErrCh := make(chan error, 1)
	go func() {
		funnelHealthy.Store(true)
		defer funnelHealthy.Store(false)
		serveErrCh <- httpSrv.Serve(ln)
	}()

	emitEvent(eventCb, "funnel_ready", funnelURL)
	emitEvent(eventCb, "state", "Verifying")

	// Probe the public Funnel endpoint (/health) until it responds HTTP 200 OK
	// or the 90-second verification budget expires. Using /health avoids false
	// timeouts on 2FA-enabled nodes. On timeout (common behind hairpin-NAT
	// routers even when external Funnel traffic works), emit "Unverified"
	// instead of "error".
	probeDone := make(chan struct{})
	defer close(probeDone)
	go func() {
		probeCtx, probeCancel := context.WithTimeout(runCtx, 90*time.Second)
		defer probeCancel()

		select {
		case <-probeDone:
			return
		case <-probeCtx.Done():
			return
		case <-time.After(300 * time.Millisecond):
		}

		probeURL := funnelURL + "/health"
		client := &http.Client{Timeout: 10 * time.Second}
		for attempt := 1; ; attempt++ {
			select {
			case <-probeDone:
				return
			case <-runCtx.Done():
				return
			case <-probeCtx.Done():
				msg := "Tailscale Funnel self-verification timed out (90s) — tunnel may still be reachable externally (NAT hairpinning)"
				fmt.Fprintf(os.Stderr, "[tsnet] %s\n", msg)
				emitEvent(eventCb, "state", "Unverified")
				return
			default:
			}
			req, reqErr := http.NewRequestWithContext(probeCtx, http.MethodGet, probeURL, nil)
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
					fmt.Fprintf(os.Stderr, "[tsnet] Funnel probe attempt %d got HTTP %d\n", attempt, resp.StatusCode)
				} else {
					if runCtx.Err() != nil {
						return
					}
					if probeCtx.Err() != nil {
						msg := "Tailscale Funnel self-verification timed out (90s) — tunnel may still be reachable externally (NAT hairpinning)"
						fmt.Fprintf(os.Stderr, "[tsnet] %s\n", msg)
						emitEvent(eventCb, "state", "Unverified")
						return
					}
					fmt.Fprintf(os.Stderr, "[tsnet] Funnel probe attempt %d error: %v\n", attempt, doErr)
				}
			}
			probeSleep := 2500 * time.Millisecond
			if attempt <= 10 {
				probeSleep = 1 * time.Second
			}
			select {
			case <-probeDone:
				return
			case <-runCtx.Done():
				return
			case <-probeCtx.Done():
				msg := "Tailscale Funnel self-verification timed out (90s) — tunnel may still be reachable externally (NAT hairpinning)"
				fmt.Fprintf(os.Stderr, "[tsnet] %s\n", msg)
				emitEvent(eventCb, "state", "Unverified")
				return
			case <-time.After(probeSleep):
			}
		}
	}()

	if err := <-serveErrCh; err != nil {
		if runCtx.Err() != nil || errors.Is(err, http.ErrServerClosed) {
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
