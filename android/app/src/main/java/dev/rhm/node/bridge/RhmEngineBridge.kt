package dev.rhm.node.bridge

import android.content.Context
import android.os.Build
import android.os.Environment
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.launch
import uniffi.rhm_android.AndroidDeviceBridge
import uniffi.rhm_android.AndroidEventListener
import uniffi.rhm_android.AndroidNodeConfig
import uniffi.rhm_android.AndroidNodeEvent
import uniffi.rhm_android.RhmAndroidRuntime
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
    val allowDeviceActions: Boolean = true,
    val allowPim: Boolean = false,
    val localUrl: String? = null,
    val publicUrl: String? = null,
    val mcpEndpoint: String? = null,
    val bearerToken: String? = null,
    val tailscaleAuthUrl: String? = null,
    val tailscaleState: String? = null,
    val lastError: String? = null,
    val nativeLoaded: Boolean = false,
    val logs: List<LogEntry> = emptyList(),
) {
    /** Cloudflare Quick Tunnel is always No-Auth; Tailscale Funnel uses Bearer auth. */
    val isNoAuth: Boolean
        get() = tunnelMode == TunnelMode.CLOUDFLARE

    fun buildClientConfigJson(): String {
        val url = mcpEndpoint ?: localUrl?.let { "$it/mcp" } ?: "http://127.0.0.1:$port/mcp"
        val headersBlock = if (!isNoAuth && !bearerToken.isNullOrBlank()) {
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
 * Process-wide state holder and UniFFI bridge adapter for `librhm_android.so`.
 */
object RhmEngineBridge {
    private val _state = MutableStateFlow(NodeUiState())
    val state: StateFlow<NodeUiState> = _state.asStateFlow()

    private val engineScope = CoroutineScope(SupervisorJob() + Dispatchers.IO)
    private val timeFmt = SimpleDateFormat("HH:mm:ss", Locale.US)

    @Volatile
    private var runtime: RhmAndroidRuntime? = null

    init {
        val loaded = tryLoadNativeLib()
        _state.update { it.copy(nativeLoaded = loaded) }
        appendLog(
            if (loaded) "INFO" else "WARN",
            if (loaded) "Loaded native librhm_android.so"
            else "librhm_android.so not bundled yet"
        )
    }

    private fun tryLoadNativeLib(): Boolean = try {
        System.loadLibrary("rhm_android")
        true
    } catch (_: UnsatisfiedLinkError) {
        false
    }

    private fun getOrCreateRuntime(): RhmAndroidRuntime {
        runtime?.let { return it }
        return synchronized(this) {
            runtime ?: RhmAndroidRuntime().also { runtime = it }
        }
    }

    fun updateTunnelMode(mode: TunnelMode) {
        _state.update {
            it.copy(
                tunnelMode = mode,
                tailscaleAuthUrl = null,
                tailscaleState = null,
                lastError = null,
            )
        }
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
        engineScope.launch {
            try {
                runtime?.setReadOnly(enabled)
            } catch (error: Throwable) {
                appendLog("WARN", "Failed to update native read_only: ${error.message}")
            }
        }
    }

    fun setPaused(paused: Boolean) {
        _state.update { it.copy(paused = paused) }
        appendLog("INFO", if (paused) "Node paused (control/status only)" else "Node resumed")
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

        val appContext = context.applicationContext ?: context
        val stateDir = File(appContext.filesDir, "tsnet-state").apply { mkdirs() }
        val tokenFile = File(appContext.filesDir, ".mcp_token")
        val workspaceDir = Environment.getExternalStorageDirectory()?.absolutePath
            ?: appContext.filesDir.absolutePath
        val isCloudflare = current.tunnelMode == TunnelMode.CLOUDFLARE

        _state.update {
            it.copy(
                status = NodeStatus.STARTING,
                lastError = null,
                tailscaleAuthUrl = null,
                tailscaleState = null,
                publicUrl = null,
                mcpEndpoint = null,
                bearerToken = if (isCloudflare) null else it.bearerToken,
            )
        }
        appendLog(
            "INFO",
            "Starting '${current.serverName}' on 127.0.0.1:${current.port} (${current.tunnelMode.label})"
        )

        if (!current.nativeLoaded) {
            onEngineError("Native librhm_android.so is not bundled in this APK.")
            return
        }

        val config = AndroidNodeConfig(
            host = "127.0.0.1",
            port = current.port.toUShort(),
            workspace = workspaceDir,
            readOnly = current.readOnly,
            noShell = false,
            token = null,
            noAuth = isCloudflare,
            serverName = current.serverName.ifBlank { null },
            funnel = !isCloudflare,
            cloudflare = isCloudflare,
            tokenFile = tokenFile.absolutePath,
            stateDir = stateDir.absolutePath,
        )

        val deviceBridgeImpl = AndroidDeviceBridgeImpl(appContext)
        val deviceBridge = object : AndroidDeviceBridge {
            override fun deviceInfo(argsJson: String): String =
                deviceBridgeImpl.deviceInfo(argsJson)

            override fun deviceControl(argsJson: String): String =
                deviceBridgeImpl.deviceControl(argsJson)

            override fun deviceCapture(argsJson: String): String =
                deviceBridgeImpl.deviceCapture(argsJson)

            override fun deviceMessages(argsJson: String): String =
                deviceBridgeImpl.deviceMessages(argsJson)
        }

        val listener = object : AndroidEventListener {
            override fun onEvent(event: AndroidNodeEvent) {
                handleNativeEvent(event)
            }
        }

        engineScope.launch {
            try {
                val rt = getOrCreateRuntime()
                if (rt.isRunning()) {
                    rt.stop()
                }
                val boundAddr = rt.start(config, listener, deviceBridge)
                appendLog("INFO", "Engine bound on $boundAddr")
            } catch (error: Throwable) {
                onEngineError(error.message ?: error.javaClass.simpleName)
            }
        }
    }

    fun stop() {
        val currentStatus = _state.value.status
        if (currentStatus == NodeStatus.STOPPED && runtime?.isRunning() != true) return
        appendLog("INFO", "Stopping rhm-node...")
        _state.update {
            it.copy(
                status = NodeStatus.STOPPED,
                localUrl = null,
                publicUrl = null,
                mcpEndpoint = null,
                tailscaleAuthUrl = null,
                tailscaleState = null,
            )
        }
        engineScope.launch {
            try {
                runtime?.stop()
                appendLog("INFO", "Node stopped")
            } catch (error: Throwable) {
                appendLog("WARN", "Stop warning: ${error.message}")
            }
        }
    }

    private fun handleNativeEvent(event: AndroidNodeEvent) {
        when (event) {
            is AndroidNodeEvent.Listening -> {
                val isTailscale = _state.value.tunnelMode == TunnelMode.TAILSCALE
                _state.update {
                    it.copy(
                        // Stay in STARTING until Tailscale Funnel finishes auth/ready;
                        // CloudflareReady fires right after start_node binds.
                        status = if (isTailscale && it.publicUrl == null) NodeStatus.STARTING else NodeStatus.RUNNING,
                        localUrl = "http://${event.addr}",
                        bearerToken = event.bearerToken,
                    )
                }
                appendLog("INFO", "Listening on http://${event.addr} (${event.authMode})")
            }
            is AndroidNodeEvent.CloudflareReady -> {
                _state.update {
                    it.copy(
                        status = NodeStatus.RUNNING,
                        publicUrl = event.url.trimEnd('/'),
                        mcpEndpoint = event.mcpUrl,
                        lastError = null,
                    )
                }
                appendLog("INFO", "Cloudflare Quick Tunnel active (${event.edge}): ${event.mcpUrl}")
            }
            is AndroidNodeEvent.TailscaleStarting -> {
                _state.update { it.copy(tailscaleState = "Starting") }
                appendLog("INFO", "Starting Tailscale Funnel (${event.hostname}:${event.port})...")
            }
            is AndroidNodeEvent.TailscaleState -> {
                _state.update { it.copy(tailscaleState = event.state) }
                appendLog("INFO", "Tailscale state: ${event.state}")
            }
            is AndroidNodeEvent.TailscaleAuthUrl -> {
                onTailscaleAuthUrl(event.url)
            }
            is AndroidNodeEvent.TailscaleReady -> {
                onTunnelReady(event.url, _state.value.bearerToken)
            }
            is AndroidNodeEvent.TailscaleError -> {
                onEngineError("Tailscale: ${event.message}")
            }
            is AndroidNodeEvent.Stopped -> {
                _state.update {
                    it.copy(
                        status = NodeStatus.STOPPED,
                        localUrl = null,
                        publicUrl = null,
                        mcpEndpoint = null,
                        tailscaleAuthUrl = null,
                        tailscaleState = null,
                    )
                }
                appendLog("INFO", "Engine stopped")
            }
        }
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
                tailscaleState = "Running",
                lastError = null,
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
