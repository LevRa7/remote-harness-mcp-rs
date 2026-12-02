package dev.rhm.node.bridge

import android.content.Context
import android.os.Build
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.update
import java.io.File
import java.text.SimpleDateFormat
import java.util.Date
import java.util.Locale

enum class TunnelMode(val label: String) {
    CLOUDFLARE("Cloudflare Quick"),
    TAILSCALE("Tailscale Funnel"),
}

enum class NodeStatus {
    STOPPED,
    STARTING,
    RUNNING,
    ERROR,
}

data class LogEntry(
    val timestamp: String,
    val level: String,
    val message: String,
)

data class NodeUiState(
    val status: NodeStatus = NodeStatus.STOPPED,
    val tunnelMode: TunnelMode = TunnelMode.CLOUDFLARE,
    val port: Int = 18096,
    val serverName: String = defaultAndroidServerName(),
    val readOnly: Boolean = false,
    val paused: Boolean = false,
    val noAuth: Boolean = false,
    val allowDeviceActions: Boolean = true,
    val allowPim: Boolean = false,
    val localUrl: String? = null,
    val publicUrl: String? = null,
    val mcpEndpoint: String? = null,
    val bearerToken: String? = null,
    val tailscaleAuthUrl: String? = null,
    val lastError: String? = null,
    val nativeLoaded: Boolean = false,
    val logs: List<LogEntry> = emptyList(),
) {
    fun buildClientConfigJson(): String {
        val url = mcpEndpoint ?: localUrl?.let { "$it/mcp" } ?: "http://127.0.0.1:$port/mcp"
        val headersBlock = if (!noAuth && !bearerToken.isNullOrBlank()) {
            """,
      "headers": {
        "Authorization": "Bearer $bearerToken"
      }"""
        } else {
            ""
        }
        return """{
  "mcpServers": {
    "$serverName": {
      "url": "$url"$headersBlock
    }
  }
}"""
    }
}

fun defaultAndroidServerName(): String {
    val raw = (Build.MODEL ?: "android")
        .lowercase(Locale.US)
        .replace(Regex("[^a-z0-9]+"), "-")
        .trim('-')
        .ifEmpty { "android" }
    return if (raw.endsWith("-mcp")) raw else "$raw-mcp"
}

/**
 * Process-wide state holder and UniFFI bridge adapter.
 *
 * When `librhm_node.so` (Phase 6.1b-core) is bundled in `jniLibs/arm64-v8a/`,
 * this object delegates lifecycle calls to the generated UniFFI bindings.
 */
object RhmEngineBridge {
    private val _state = MutableStateFlow(NodeUiState())
    val state: StateFlow<NodeUiState> = _state.asStateFlow()

    private val timeFmt = SimpleDateFormat("HH:mm:ss", Locale.US)

    init {
        val loaded = tryLoadNativeLib()
        _state.update { it.copy(nativeLoaded = loaded) }
        appendLog(
            if (loaded) "INFO" else "WARN",
            if (loaded) "Loaded native librhm_android.so"
            else "librhm_android.so not bundled yet (UI preview mode; run Phase 6.1b-core cargo-ndk build)"
        )
    }

    private fun tryLoadNativeLib(): Boolean = try {
        System.loadLibrary("rhm_android")
        true
    } catch (_: UnsatisfiedLinkError) {
        false
    }

    fun updateTunnelMode(mode: TunnelMode) {
        _state.update { it.copy(tunnelMode = mode) }
    }

    fun updatePort(port: Int) {
        if (port in 1024..65535) {
            _state.update { it.copy(port = port) }
        }
    }

    fun updateServerName(name: String) {
        _state.update { it.copy(serverName = name.trim()) }
    }

    fun setReadOnly(enabled: Boolean) {
        _state.update { it.copy(readOnly = enabled) }
        appendLog("INFO", "Policy updated: read_only=$enabled")
        // Phase 6.1b-core hook: call nativeHandle?.setReadOnly(enabled)
    }

    fun setPaused(paused: Boolean) {
        _state.update { it.copy(paused = paused) }
        appendLog("INFO", if (paused) "Node paused (control/status only)" else "Node resumed")
    }

    fun setNoAuth(enabled: Boolean) {
        _state.update { it.copy(noAuth = enabled) }
    }

    fun setAllowDeviceActions(enabled: Boolean) {
        _state.update { it.copy(allowDeviceActions = enabled) }
        appendLog("INFO", "Policy updated: allow_device_actions=$enabled")
    }

    fun setAllowPim(enabled: Boolean) {
        _state.update { it.copy(allowPim = enabled) }
        appendLog("INFO", "Policy updated: allow_pim=$enabled")
    }

    fun start(context: Context) {
        val current = _state.value
        if (current.status == NodeStatus.RUNNING || current.status == NodeStatus.STARTING) return

        val stateDir = File(context.filesDir, "tsnet-state").apply { mkdirs() }
        val tokenFile = File(context.filesDir, ".mcp_token")

        _state.update {
            it.copy(
                status = NodeStatus.STARTING,
                lastError = null,
                tailscaleAuthUrl = null,
                publicUrl = null,
                mcpEndpoint = null,
            )
        }
        appendLog(
            "INFO",
            "Starting node '${current.serverName}' on 127.0.0.1:${current.port} (${current.tunnelMode.label})"
        )
        appendLog("DEBUG", "State dir: ${stateDir.absolutePath}, token file: ${tokenFile.absolutePath}")

        if (!current.nativeLoaded) {
            _state.update {
                it.copy(
                    status = NodeStatus.ERROR,
                    lastError = "Native librhm_node.so is not bundled yet. Build crates/rhm-android with cargo-ndk.",
                )
            }
            appendLog("ERROR", "Cannot start engine: librhm_node.so missing")
            return
        }

        // Phase 6.1b-core UniFFI integration point:
        // startNativeNode(current, stateDir.absolutePath, tokenFile.absolutePath)
        _state.update {
            it.copy(
                status = NodeStatus.RUNNING,
                localUrl = "http://127.0.0.1:${current.port}",
            )
        }
    }

    fun stop() {
        if (_state.value.status == NodeStatus.STOPPED) return
        appendLog("INFO", "Stopping rhm-node...")
        // Phase 6.1b-core UniFFI integration point: stopNativeNode()
        _state.update {
            it.copy(
                status = NodeStatus.STOPPED,
                localUrl = null,
                publicUrl = null,
                mcpEndpoint = null,
                tailscaleAuthUrl = null,
            )
        }
        appendLog("INFO", "Node stopped")
    }

    fun onTailscaleAuthUrl(url: String) {
        _state.update { it.copy(tailscaleAuthUrl = url) }
        appendLog("INFO", "Tailscale login required: $url")
    }

    fun onTunnelReady(publicUrl: String, token: String?) {
        val normalized = publicUrl.trimEnd('/')
        _state.update {
            it.copy(
                status = NodeStatus.RUNNING,
                publicUrl = normalized,
                mcpEndpoint = "$normalized/mcp",
                bearerToken = token ?: it.bearerToken,
                tailscaleAuthUrl = null,
            )
        }
        appendLog("INFO", "Tunnel active: $normalized/mcp")
    }

    fun onEngineError(message: String) {
        _state.update {
            it.copy(
                status = NodeStatus.ERROR,
                lastError = message,
            )
        }
        appendLog("ERROR", message)
    }

    fun clearLogs() {
        _state.update { it.copy(logs = emptyList()) }
    }

    fun appendLog(level: String, message: String) {
        val entry = LogEntry(
            timestamp = timeFmt.format(Date()),
            level = level,
            message = message,
        )
        _state.update { current ->
            val updated = (current.logs + entry).takeLast(250)
            current.copy(logs = updated)
        }
    }
}
