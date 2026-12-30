package dev.rhm.node.bridge

import android.content.Context
import android.content.SharedPreferences
import android.net.ConnectivityManager
import android.os.Build
import android.os.Environment
import android.system.Os
import java.net.Inet4Address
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
    OPENTUNNEL("OpenTunnel"),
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
    /** Both Cloudflare Quick Tunnel and Tailscale Funnel use Bearer/query token auth. */
    val isNoAuth: Boolean
        get() = false

    /** Full shareable MCP URL, including `?token=...` when auth is enabled. */
    val fullEndpointUrl: String?
        get() {
            val endpoint = mcpEndpoint ?: return null
            return if (!isNoAuth && !bearerToken.isNullOrBlank()) {
                "$endpoint?token=$bearerToken"
            } else {
                endpoint
            }
        }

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

    private const val PREFS_NAME = "rhm_node_prefs"
    private const val KEY_TUNNEL_MODE = "tunnel_mode"
    private const val KEY_PORT = "port"
    private const val KEY_SERVER_NAME = "server_name"
    private const val KEY_READ_ONLY = "read_only"
    private const val KEY_ALLOW_DEVICE_ACTIONS = "allow_device_actions"
    private const val KEY_ALLOW_PIM = "allow_pim"

    @Volatile
    private var prefs: SharedPreferences? = null

    @Volatile
    private var initialized = false

    @Volatile
    private var runtime: RhmAndroidRuntime? = null

    @Volatile
    private var deviceBridgeImpl: AndroidDeviceBridgeImpl? = null

    init {
        val loaded = tryLoadNativeLib()
        _state.update { it.copy(nativeLoaded = loaded) }
        appendLog(
            if (loaded) "INFO" else "WARN",
            if (loaded) "Loaded native librhm_android.so"
            else "librhm_android.so not bundled yet"
        )
    }

    /**
     * Load persisted settings from [SharedPreferences]. Safe to call from both
     * `MainActivity.onCreate` and `RhmForegroundService.onCreate`.
     */
    fun init(context: Context) {
        if (initialized) return
        synchronized(this) {
            if (initialized) return
            val appContext = context.applicationContext ?: context
            val sp = appContext.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
            prefs = sp

            val savedMode = sp.getString(KEY_TUNNEL_MODE, null)?.let { name ->
                TunnelMode.entries.firstOrNull { it.name == name }
            } ?: TunnelMode.CLOUDFLARE
            val savedPort = sp.getInt(KEY_PORT, 18096).let { if (it in 1024..65535) it else 18096 }
            val savedName = sp.getString(KEY_SERVER_NAME, null)
                ?.trim()
                ?.takeIf { it.isNotEmpty() }
                ?: defaultAndroidServerName()
            val savedReadOnly = sp.getBoolean(KEY_READ_ONLY, false)
            val savedDeviceActions = sp.getBoolean(KEY_ALLOW_DEVICE_ACTIONS, true)
            val savedPim = sp.getBoolean(KEY_ALLOW_PIM, false)

            _state.update {
                it.copy(
                    tunnelMode = savedMode,
                    port = savedPort,
                    serverName = savedName,
                    readOnly = savedReadOnly,
                    allowDeviceActions = savedDeviceActions,
                    allowPim = savedPim,
                )
            }
            initialized = true
        }
    }

    private fun savePref(block: SharedPreferences.Editor.() -> Unit) {
        prefs?.edit()?.apply(block)?.apply()
    }

    private fun resolveAndroidDnsServers(context: Context): String = try {
        val cm = context.getSystemService(Context.CONNECTIVITY_SERVICE) as? ConnectivityManager
        val linkProps = cm?.activeNetwork?.let { cm.getLinkProperties(it) }
        val servers = linkProps?.dnsServers.orEmpty()
        // Prefer IPv4 DNS servers first so Go avoids unreachable IPv6 routes on Wi-Fi-only networks.
        val sorted = servers.sortedBy { if (it is Inet4Address) 0 else 1 }
        sorted.mapNotNull { it.hostAddress?.takeIf(String::isNotBlank) }.distinct().joinToString(",")
    } catch (_: Throwable) {
        ""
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
        savePref { putString(KEY_TUNNEL_MODE, mode.name) }
    }

    fun updatePort(port: Int) {
        if (port in 1024..65535) {
            _state.update { it.copy(port = port) }
            savePref { putInt(KEY_PORT, port) }
        }
    }

    fun updateServerName(name: String) {
        val trimmed = name.trim()
        _state.update { it.copy(serverName = trimmed) }
        savePref { putString(KEY_SERVER_NAME, trimmed) }
    }

    fun setReadOnly(enabled: Boolean) {
        _state.update { it.copy(readOnly = enabled) }
        savePref { putBoolean(KEY_READ_ONLY, enabled) }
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
        engineScope.launch {
            try {
                runtime?.setPaused(paused)
            } catch (error: Throwable) {
                appendLog("WARN", "Failed to update native paused: ${error.message}")
            }
        }
    }

    fun setAllowDeviceActions(enabled: Boolean) {
        _state.update { it.copy(allowDeviceActions = enabled) }
        savePref { putBoolean(KEY_ALLOW_DEVICE_ACTIONS, enabled) }
        appendLog("INFO", "Policy updated: allow_device_actions=$enabled")
        syncDevicePolicyToNative()
    }

    fun setAllowPim(enabled: Boolean) {
        _state.update { it.copy(allowPim = enabled) }
        savePref { putBoolean(KEY_ALLOW_PIM, enabled) }
        appendLog("INFO", "Policy updated: allow_pim=$enabled")
        syncDevicePolicyToNative()
    }

    private fun syncDevicePolicyToNative() {
        val snapshot = _state.value
        engineScope.launch {
            try {
                runtime?.setDeviceBridgePolicy(snapshot.allowDeviceActions, snapshot.allowPim)
            } catch (error: Throwable) {
                appendLog("WARN", "Failed to update native device policy: ${error.message}")
            }
        }
    }

    fun start(context: Context) {
        init(context)
        val current = _state.value
        if (current.status == NodeStatus.RUNNING || current.status == NodeStatus.STARTING) return

        val appContext = context.applicationContext ?: context
        val stateDir = File(appContext.filesDir, "tsnet-state").apply { mkdirs() }
        val tokenFile = File(appContext.filesDir, ".mcp_token")
        val tsFunnelBin = File(appContext.applicationInfo.nativeLibraryDir, "libtsfunnel.so")
        try {
            Os.setenv("RHM_TSFUNNEL_BIN", tsFunnelBin.absolutePath, true)
            Os.setenv("HOME", appContext.filesDir.absolutePath, true)
            Os.setenv("XDG_CACHE_HOME", appContext.cacheDir.absolutePath, true)
            Os.setenv("XDG_DATA_HOME", appContext.filesDir.absolutePath, true)
            val model = Build.MODEL?.trim().orEmpty()
            if (model.isNotEmpty()) {
                Os.setenv("RHM_ANDROID_MODEL", model, true)
            }
            val socModel = (
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) Build.SOC_MODEL else Build.HARDWARE
            )?.trim().orEmpty()
            if (socModel.isNotEmpty()) {
                Os.setenv("RHM_ANDROID_SOC_MODEL", socModel, true)
            }
            val dnsList = resolveAndroidDnsServers(appContext)
            if (dnsList.isNotEmpty()) {
                Os.setenv("RHM_ANDROID_DNS", dnsList, true)
            }
        } catch (error: Throwable) {
            appendLog("WARN", "Failed to set native env: ${error.message}")
        }
        val workspaceDir = Environment.getExternalStorageDirectory()?.absolutePath
            ?: appContext.filesDir.absolutePath
        val isCloudflare = current.tunnelMode == TunnelMode.CLOUDFLARE
        val isOpenTunnel = current.tunnelMode == TunnelMode.OPENTUNNEL
        val isTailscale = current.tunnelMode == TunnelMode.TAILSCALE

        _state.update {
            it.copy(
                status = NodeStatus.STARTING,
                lastError = null,
                tailscaleAuthUrl = null,
                tailscaleState = null,
                publicUrl = null,
                mcpEndpoint = null,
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
            noAuth = false,
            serverName = current.serverName.ifBlank { null },
            funnel = isTailscale,
            cloudflare = isCloudflare,
            opentunnel = isOpenTunnel,
            tokenFile = tokenFile.absolutePath,
            stateDir = stateDir.absolutePath,
            allowDeviceActions = current.allowDeviceActions,
            allowPim = current.allowPim,
        )

        deviceBridgeImpl?.shutdown()
        val bridgeImpl = AndroidDeviceBridgeImpl(appContext)
        deviceBridgeImpl = bridgeImpl
        val deviceBridge = object : AndroidDeviceBridge {
            override fun deviceInfo(argsJson: String): String =
                bridgeImpl.deviceInfo(argsJson)

            override fun deviceControl(argsJson: String): String =
                bridgeImpl.deviceControl(argsJson)

            override fun deviceCapture(argsJson: String): String =
                bridgeImpl.deviceCapture(argsJson)

            override fun deviceMessages(argsJson: String): String =
                bridgeImpl.deviceMessages(argsJson)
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

    fun resetTailscaleAccount(context: Context, onCleared: (() -> Unit)? = null) {
        val appContext = context.applicationContext ?: context
        appendLog("INFO", "Resetting Tailscale account state...")
        _state.update {
            it.copy(
                status = NodeStatus.STOPPED,
                localUrl = null,
                publicUrl = null,
                mcpEndpoint = null,
                tailscaleAuthUrl = null,
                tailscaleState = null,
                lastError = null,
            )
        }
        engineScope.launch {
            try {
                if (runtime?.isRunning() == true) {
                    runtime?.stop()
                }
                val stateDir = File(appContext.filesDir, "tsnet-state")
                if (stateDir.exists()) {
                    stateDir.deleteRecursively()
                }
                stateDir.mkdirs()
                appendLog("INFO", "Tailscale account cleared — ready to sign in with a new account")
                onCleared?.invoke()
            } catch (error: Throwable) {
                appendLog("WARN", "Failed to clear Tailscale state: ${error.message}")
            }
        }
    }

    fun shutdownDeviceBridge() {
        val bridge = deviceBridgeImpl
        deviceBridgeImpl = null
        bridge?.shutdown()
    }

    fun stop() {
        shutdownDeviceBridge()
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
                _state.update {
                    it.copy(
                        // Stay in STARTING until the public tunnel (Cloudflare or Tailscale)
                        // is ready so 127.0.0.1 is not flashed as the endpoint.
                        status = if (it.publicUrl == null) NodeStatus.STARTING else NodeStatus.RUNNING,
                        localUrl = "http://${event.addr}",
                        bearerToken = event.bearerToken,
                    )
                }
                appendLog("INFO", "Local server bound on http://${event.addr} (${event.authMode})")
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
            is AndroidNodeEvent.OpenTunnelStarting -> {
                appendLog("INFO", "Starting OpenTunnel blind TLS bridge...")
            }
            is AndroidNodeEvent.OpenTunnelState -> {
                appendLog("INFO", "OpenTunnel: ${event.state}")
            }
            is AndroidNodeEvent.OpenTunnelReady -> {
                onTunnelReady(event.url, _state.value.bearerToken)
            }
            is AndroidNodeEvent.OpenTunnelError -> {
                onEngineError("OpenTunnel: ${event.message}")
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
            is AndroidNodeEvent.ToolCall -> {
                val level = if (event.ok) "MCP" else "ERROR"
                val argsPart = if (event.argsSummary.isBlank()) "" else "(${event.argsSummary})"
                appendLog(
                    level,
                    "${event.tool}$argsPart [${event.elapsedMs}ms] → ${event.resultSummary}"
                )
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
