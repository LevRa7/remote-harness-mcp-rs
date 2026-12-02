//go:build android

package main

import (
	// Registers netmon.HookInterfacesFallback (synthetic outbound-route interface)
	// and androiddns so tsnet does not fail with "netlinkrib: permission denied"
	// on Android 11+ (API 30+) app UIDs.
	_ "tailscale.com/feature/androidbin"
)
