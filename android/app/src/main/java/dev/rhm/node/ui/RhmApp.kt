package dev.rhm.node.ui

import android.Manifest
import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.net.Uri
import android.os.Build
import android.os.PowerManager
import android.provider.Settings
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.animation.AnimatedVisibility
import androidx.compose.foundation.background
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.outlined.Bolt
import androidx.compose.material.icons.outlined.CheckCircle
import androidx.compose.material.icons.outlined.ContentCopy
import androidx.compose.material.icons.outlined.DeleteSweep
import androidx.compose.material.icons.outlined.Hub
import androidx.compose.material.icons.outlined.OpenInBrowser
import androidx.compose.material.icons.outlined.PlayArrow
import androidx.compose.material.icons.outlined.QrCode2
import androidx.compose.material.icons.outlined.Security
import androidx.compose.material.icons.outlined.Stop
import androidx.compose.material.icons.outlined.Terminal
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.Card
import androidx.compose.material3.CardDefaults
import androidx.compose.material3.CenterAlignedTopAppBar
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.FilledTonalButton
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.NavigationBar
import androidx.compose.material3.NavigationBarItem
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Scaffold
import androidx.compose.material3.SegmentedButton
import androidx.compose.material3.SegmentedButtonDefaults
import androidx.compose.material3.SingleChoiceSegmentedButtonRow
import androidx.compose.material3.SnackbarHost
import androidx.compose.material3.SnackbarHostState
import androidx.compose.material3.Switch
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.core.content.ContextCompat
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import dev.rhm.node.bridge.LogEntry
import dev.rhm.node.bridge.NodeStatus
import dev.rhm.node.bridge.NodeUiState
import dev.rhm.node.bridge.RhmEngineBridge
import dev.rhm.node.bridge.TunnelMode
import dev.rhm.node.service.RhmForegroundService
import kotlinx.coroutines.launch

private enum class NavTab(val label: String) {
    NODE("Node"),
    ACCESS("Access"),
    LOGS("Logs"),
}

@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun RhmApp(
    onOpenAuthUrl: (String) -> Unit,
) {
    val state by RhmEngineBridge.state.collectAsStateWithLifecycle()
    val context = LocalContext.current
    val snackbar = remember { SnackbarHostState() }
    val scope = rememberCoroutineScope()
    var selectedTab by rememberSaveable { mutableIntStateOf(0) }
    var lastOpenedAuthUrl by rememberSaveable { mutableStateOf<String?>(null) }

    // Automatically launch Tailscale authorization page as soon as tsnet emits AuthURL.
    LaunchedEffect(state.tailscaleAuthUrl) {
        val authUrl = state.tailscaleAuthUrl
        if (authUrl != null && authUrl != lastOpenedAuthUrl) {
            lastOpenedAuthUrl = authUrl
            onOpenAuthUrl(authUrl)
        } else if (authUrl == null) {
            lastOpenedAuthUrl = null
        }
    }

    fun copyToClipboard(label: String, text: String) {
        val cm = context.getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
        cm.setPrimaryClip(ClipData.newPlainText(label, text))
        scope.launch { snackbar.showSnackbar("$label copied") }
    }

    Scaffold(
        snackbarHost = { SnackbarHost(snackbar) },
        topBar = {
            CenterAlignedTopAppBar(
                title = {
                    Row(verticalAlignment = Alignment.CenterVertically) {
                        StatusDot(state.status)
                        Spacer(Modifier.width(10.dp))
                        Text(
                            text = "Remote Harness MCP",
                            style = MaterialTheme.typography.titleMedium,
                            fontWeight = FontWeight.SemiBold,
                        )
                    }
                },
            )
        },
        bottomBar = {
            NavigationBar {
                NavTab.entries.forEachIndexed { idx, tab ->
                    NavigationBarItem(
                        selected = selectedTab == idx,
                        onClick = { selectedTab = idx },
                        icon = {
                            when (tab) {
                                NavTab.NODE -> Icon(Icons.Outlined.Hub, contentDescription = tab.label)
                                NavTab.ACCESS -> Icon(Icons.Outlined.Security, contentDescription = tab.label)
                                NavTab.LOGS -> Icon(Icons.Outlined.Terminal, contentDescription = tab.label)
                            }
                        },
                        label = { Text(tab.label) },
                    )
                }
            }
        },
    ) { padding ->
        Box(
            modifier = Modifier
                .fillMaxSize()
                .padding(padding)
        ) {
            when (NavTab.entries[selectedTab]) {
                NavTab.NODE -> DashboardScreen(
                    state = state,
                    onStart = { RhmForegroundService.startService(context) },
                    onStop = { RhmForegroundService.stopService(context) },
                    onCopy = ::copyToClipboard,
                    onOpenAuthUrl = onOpenAuthUrl,
                )
                NavTab.ACCESS -> AccessScreen(state = state)
                NavTab.LOGS -> LogsScreen(
                    logs = state.logs,
                    onClear = { RhmEngineBridge.clearLogs() },
                    onCopyAll = {
                        val dump = state.logs.joinToString("\n") {
                            "[${it.timestamp}] ${it.level}: ${it.message}"
                        }
                        copyToClipboard("Logs", dump)
                    },
                )
            }
        }
    }
}

@Composable
private fun StatusDot(status: NodeStatus) {
    val color = when (status) {
        NodeStatus.RUNNING -> Color(0xFF22C55E)
        NodeStatus.STARTING -> Color(0xFFF59E0B)
        NodeStatus.ERROR -> MaterialTheme.colorScheme.error
        NodeStatus.STOPPED -> MaterialTheme.colorScheme.outline
    }
    Box(
        modifier = Modifier
            .size(10.dp)
            .clip(CircleShape)
            .background(color)
    )
}

@OptIn(ExperimentalMaterial3Api::class)
@Composable
private fun DashboardScreen(
    state: NodeUiState,
    onStart: () -> Unit,
    onStop: () -> Unit,
    onCopy: (String, String) -> Unit,
    onOpenAuthUrl: (String) -> Unit,
) {
    val isRunning = state.status == NodeStatus.RUNNING || state.status == NodeStatus.STARTING
    var portInput by rememberSaveable(state.port) { mutableStateOf(state.port.toString()) }
    var nameInput by rememberSaveable(state.serverName) { mutableStateOf(state.serverName) }
    var showQrDialog by rememberSaveable { mutableStateOf(false) }

    if (showQrDialog) {
        val displayUrl = state.mcpEndpoint ?: state.localUrl?.let { "$it/mcp" } ?: "http://127.0.0.1:${state.port}/mcp"
        QrShareDialog(
            mcpUrl = displayUrl,
            clientConfigJson = state.buildClientConfigJson(),
            onCopy = onCopy,
            onDismiss = { showQrDialog = false },
        )
    }

    Column(
        modifier = Modifier
            .fillMaxSize()
            .verticalScroll(rememberScrollState())
            .padding(horizontal = 16.dp, vertical = 12.dp),
        verticalArrangement = Arrangement.spacedBy(14.dp),
    ) {
        // Hero Status & Control Card
        Card(
            colors = CardDefaults.cardColors(
                containerColor = MaterialTheme.colorScheme.surfaceVariant.copy(alpha = 0.6f)
            ),
            shape = RoundedCornerShape(20.dp),
            modifier = Modifier.fillMaxWidth(),
        ) {
            Column(
                modifier = Modifier.padding(18.dp),
                verticalArrangement = Arrangement.spacedBy(12.dp),
            ) {
                Row(
                    modifier = Modifier.fillMaxWidth(),
                    horizontalArrangement = Arrangement.SpaceBetween,
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    Column {
                        Text(
                            text = when (state.status) {
                                NodeStatus.RUNNING -> "Node Online"
                                NodeStatus.STARTING -> "Connecting..."
                                NodeStatus.ERROR -> "Error"
                                NodeStatus.STOPPED -> "Node Offline"
                            },
                            style = MaterialTheme.typography.headlineSmall,
                            fontWeight = FontWeight.Bold,
                        )
                        Text(
                            text = "${state.serverName} • :${state.port}",
                            style = MaterialTheme.typography.bodyMedium,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                        )
                    }
                    Button(
                        onClick = { if (isRunning) onStop() else onStart() },
                        colors = if (isRunning) {
                            ButtonDefaults.buttonColors(
                                containerColor = MaterialTheme.colorScheme.errorContainer,
                                contentColor = MaterialTheme.colorScheme.onErrorContainer,
                            )
                        } else {
                            ButtonDefaults.buttonColors()
                        },
                        shape = RoundedCornerShape(14.dp),
                        contentPadding = PaddingValues(horizontal = 20.dp, vertical = 12.dp),
                    ) {
                        Icon(
                            imageVector = if (isRunning) Icons.Outlined.Stop else Icons.Outlined.PlayArrow,
                            contentDescription = null,
                        )
                        Spacer(Modifier.width(6.dp))
                        Text(if (isRunning) "Stop" else "Start")
                    }
                }

                AnimatedVisibility(visible = state.lastError != null) {
                    Text(
                        text = state.lastError.orEmpty(),
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.error,
                    )
                }

                AnimatedVisibility(visible = state.tailscaleAuthUrl != null) {
                    FilledTonalButton(
                        onClick = { state.tailscaleAuthUrl?.let(onOpenAuthUrl) },
                        modifier = Modifier.fillMaxWidth(),
                    ) {
                        Icon(Icons.Outlined.OpenInBrowser, contentDescription = null)
                        Spacer(Modifier.width(8.dp))
                        Text("Approve Tailscale Login")
                    }
                }

                AnimatedVisibility(visible = state.mcpEndpoint != null || state.localUrl != null) {
                    Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
                        HorizontalDivider()
                        val displayUrl = state.mcpEndpoint ?: "${state.localUrl}/mcp"
                        Text(
                            text = displayUrl,
                            style = MaterialTheme.typography.bodyMedium,
                            fontFamily = FontFamily.Monospace,
                            maxLines = 2,
                            overflow = TextOverflow.Ellipsis,
                        )
                        Row(
                            modifier = Modifier.fillMaxWidth(),
                            horizontalArrangement = Arrangement.spacedBy(8.dp),
                        ) {
                            OutlinedButton(
                                onClick = { onCopy("MCP URL", displayUrl) },
                                modifier = Modifier.weight(1f),
                            ) {
                                Icon(Icons.Outlined.ContentCopy, contentDescription = null, modifier = Modifier.size(16.dp))
                                Spacer(Modifier.width(6.dp))
                                Text("URL")
                            }
                            OutlinedButton(
                                onClick = { onCopy("MCP Config JSON", state.buildClientConfigJson()) },
                                modifier = Modifier.weight(1f),
                            ) {
                                Icon(Icons.Outlined.ContentCopy, contentDescription = null, modifier = Modifier.size(16.dp))
                                Spacer(Modifier.width(6.dp))
                                Text("JSON")
                            }
                            OutlinedButton(
                                onClick = { showQrDialog = true },
                                modifier = Modifier.weight(0.9f),
                            ) {
                                Icon(Icons.Outlined.QrCode2, contentDescription = null, modifier = Modifier.size(16.dp))
                                Spacer(Modifier.width(4.dp))
                                Text("QR")
                            }
                            if (!state.bearerToken.isNullOrBlank()) {
                                OutlinedButton(
                                    onClick = { onCopy("Bearer Token", state.bearerToken) },
                                    modifier = Modifier.weight(1f),
                                ) {
                                    Icon(Icons.Outlined.ContentCopy, contentDescription = null, modifier = Modifier.size(16.dp))
                                    Spacer(Modifier.width(6.dp))
                                    Text("Token")
                                }
                            }
                        }
                    }
                }
            }
        }

        // Tunnel Mode Selector
        Text(
            text = "Exposure Mode",
            style = MaterialTheme.typography.labelLarge,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
        )
        SingleChoiceSegmentedButtonRow(modifier = Modifier.fillMaxWidth()) {
            TunnelMode.entries.forEachIndexed { idx, mode ->
                SegmentedButton(
                    selected = state.tunnelMode == mode,
                    onClick = {
                        if (!isRunning) {
                            RhmEngineBridge.updateTunnelMode(mode)
                            if (mode == TunnelMode.TAILSCALE) {
                                // Immediately start Tailscale Funnel to trigger auth page & activate on completion.
                                onStart()
                            }
                        }
                    },
                    enabled = !isRunning,
                    shape = SegmentedButtonDefaults.itemShape(idx, TunnelMode.entries.size),
                    label = { Text(mode.label, maxLines = 1, overflow = TextOverflow.Ellipsis) },
                )
            }
        }

        // Node Identity & Port
        Row(
            modifier = Modifier.fillMaxWidth(),
            horizontalArrangement = Arrangement.spacedBy(10.dp),
        ) {
            OutlinedTextField(
                value = nameInput,
                onValueChange = {
                    nameInput = it
                    RhmEngineBridge.updateServerName(it)
                },
                label = { Text("Server / Subdomain") },
                singleLine = true,
                enabled = !isRunning,
                modifier = Modifier.weight(1.7f),
            )
            OutlinedTextField(
                value = portInput,
                onValueChange = { raw ->
                    val digits = raw.filter { it.isDigit() }.take(5)
                    portInput = digits
                    digits.toIntOrNull()?.let { RhmEngineBridge.updatePort(it) }
                },
                label = { Text("Port") },
                singleLine = true,
                enabled = !isRunning,
                keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Number),
                modifier = Modifier.weight(1f),
            )
        }

        // Quick Toggles
        Card(
            shape = RoundedCornerShape(16.dp),
            modifier = Modifier.fillMaxWidth(),
        ) {
            Column(modifier = Modifier.padding(horizontal = 16.dp, vertical = 8.dp)) {
                ToggleRow(
                    title = "Read-Only Mode",
                    subtitle = "Block file writes, edits, and mutating commands",
                    checked = state.readOnly,
                    onCheckedChange = { RhmEngineBridge.setReadOnly(it) },
                )
                HorizontalDivider()
                ToggleRow(
                    title = "Pause Node",
                    subtitle = "Keep node reachable for status/control only",
                    checked = state.paused,
                    enabled = isRunning,
                    onCheckedChange = { RhmEngineBridge.setPaused(it) },
                )
            }
        }
    }
}

@Composable
private fun AccessScreen(state: NodeUiState) {
    val context = LocalContext.current
    var permissionTick by remember { mutableIntStateOf(0) }
    val permLauncher = rememberLauncherForActivityResult(
        ActivityResultContracts.RequestMultiplePermissions()
    ) {
        permissionTick++
    }

    val pm = context.getSystemService(Context.POWER_SERVICE) as PowerManager
    val batteryUnrestricted = remember(permissionTick) {
        pm.isIgnoringBatteryOptimizations(context.packageName)
    }

    fun isGranted(perm: String): Boolean =
        ContextCompat.checkSelfPermission(context, perm) == PackageManager.PERMISSION_GRANTED

    Column(
        modifier = Modifier
            .fillMaxSize()
            .verticalScroll(rememberScrollState())
            .padding(horizontal = 16.dp, vertical = 12.dp),
        verticalArrangement = Arrangement.spacedBy(14.dp),
    ) {
        // Background Survival Card
        Card(
            shape = RoundedCornerShape(16.dp),
            modifier = Modifier.fillMaxWidth(),
        ) {
            Row(
                modifier = Modifier
                    .fillMaxWidth()
                    .padding(16.dp),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.SpaceBetween,
            ) {
                Column(modifier = Modifier.weight(1f)) {
                    Row(verticalAlignment = Alignment.CenterVertically) {
                        Icon(Icons.Outlined.Bolt, contentDescription = null, modifier = Modifier.size(18.dp))
                        Spacer(Modifier.width(6.dp))
                        Text("Background Battery", fontWeight = FontWeight.SemiBold)
                    }
                    Text(
                        text = if (batteryUnrestricted) "Unrestricted (recommended)"
                        else "Allow unrestricted background run so Android doesn't kill the tunnel",
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                }
                Spacer(Modifier.width(10.dp))
                if (batteryUnrestricted) {
                    Icon(Icons.Outlined.CheckCircle, contentDescription = "Granted", tint = Color(0xFF22C55E))
                } else {
                    FilledTonalButton(
                        onClick = {
                            val intent = Intent(Settings.ACTION_REQUEST_IGNORE_BATTERY_OPTIMIZATIONS).apply {
                                data = Uri.parse("package:${context.packageName}")
                            }
                            context.startActivity(intent)
                        }
                    ) {
                        Text("Allow")
                    }
                }
            }
        }

        // DeviceBridge Policy Toggles
        Card(
            shape = RoundedCornerShape(16.dp),
            modifier = Modifier.fillMaxWidth(),
        ) {
            Column(modifier = Modifier.padding(horizontal = 16.dp, vertical = 8.dp)) {
                ToggleRow(
                    title = "Device Actions",
                    subtitle = "Allow torch, vibrate, volume, TTS, camera & mic capture",
                    checked = state.allowDeviceActions,
                    onCheckedChange = { RhmEngineBridge.setAllowDeviceActions(it) },
                )
                HorizontalDivider()
                ToggleRow(
                    title = "PIM Access (SMS, Calls, Contacts)",
                    subtitle = "Disabled by default for privacy (equivalent to MESH_DEVICE_PIM=1)",
                    checked = state.allowPim,
                    onCheckedChange = { RhmEngineBridge.setAllowPim(it) },
                )
            }
        }

        // Runtime Permissions
        val permissions = buildList {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
                add("Notifications" to listOf(Manifest.permission.POST_NOTIFICATIONS))
            }
            add("Camera" to listOf(Manifest.permission.CAMERA))
            add("Microphone" to listOf(Manifest.permission.RECORD_AUDIO))
            add("Location" to listOf(Manifest.permission.ACCESS_FINE_LOCATION, Manifest.permission.ACCESS_COARSE_LOCATION))
            add("SMS / Calls / Contacts" to listOf(
                Manifest.permission.READ_SMS,
                Manifest.permission.READ_CALL_LOG,
                Manifest.permission.READ_CONTACTS,
            ))
        }

        Card(
            shape = RoundedCornerShape(16.dp),
            modifier = Modifier.fillMaxWidth(),
        ) {
            Column(modifier = Modifier.padding(16.dp), verticalArrangement = Arrangement.spacedBy(10.dp)) {
                Text("Android Permissions", style = MaterialTheme.typography.titleSmall, fontWeight = FontWeight.SemiBold)
                permissions.forEachIndexed { idx, (label, perms) ->
                    val granted = remember(permissionTick) { perms.all(::isGranted) }
                    if (idx > 0) HorizontalDivider()
                    Row(
                        modifier = Modifier.fillMaxWidth(),
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.SpaceBetween,
                    ) {
                        Text(label, style = MaterialTheme.typography.bodyMedium)
                        if (granted) {
                            Icon(Icons.Outlined.CheckCircle, contentDescription = "Granted", tint = Color(0xFF22C55E))
                        } else {
                            OutlinedButton(onClick = { permLauncher.launch(perms.toTypedArray()) }) {
                                Text("Grant")
                            }
                        }
                    }
                }
            }
        }
    }
}

@Composable
private fun LogsScreen(
    logs: List<LogEntry>,
    onClear: () -> Unit,
    onCopyAll: () -> Unit,
) {
    Column(modifier = Modifier.fillMaxSize()) {
        Row(
            modifier = Modifier
                .fillMaxWidth()
                .padding(horizontal = 16.dp, vertical = 6.dp),
            horizontalArrangement = Arrangement.SpaceBetween,
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Text(
                text = "${logs.size} events",
                style = MaterialTheme.typography.labelLarge,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
            Row {
                IconButton(onClick = onCopyAll) {
                    Icon(Icons.Outlined.ContentCopy, contentDescription = "Copy logs")
                }
                IconButton(onClick = onClear) {
                    Icon(Icons.Outlined.DeleteSweep, contentDescription = "Clear logs")
                }
            }
        }
        HorizontalDivider()
        if (logs.isEmpty()) {
            Box(modifier = Modifier.fillMaxSize(), contentAlignment = Alignment.Center) {
                Text("No logs yet", color = MaterialTheme.colorScheme.onSurfaceVariant)
            }
        } else {
            LazyColumn(
                modifier = Modifier.fillMaxSize(),
                contentPadding = PaddingValues(12.dp),
                verticalArrangement = Arrangement.spacedBy(6.dp),
            ) {
                items(logs) { entry ->
                    val levelColor = when (entry.level) {
                        "ERROR" -> MaterialTheme.colorScheme.error
                        "WARN" -> Color(0xFFF59E0B)
                        "DEBUG" -> MaterialTheme.colorScheme.onSurfaceVariant
                        else -> MaterialTheme.colorScheme.primary
                    }
                    Row(
                        modifier = Modifier
                            .fillMaxWidth()
                            .horizontalScroll(rememberScrollState()),
                    ) {
                        Text(
                            text = "${entry.timestamp} ",
                            fontFamily = FontFamily.Monospace,
                            fontSize = 12.sp,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                        )
                        Text(
                            text = "[${entry.level}] ",
                            fontFamily = FontFamily.Monospace,
                            fontSize = 12.sp,
                            fontWeight = FontWeight.Bold,
                            color = levelColor,
                        )
                        Text(
                            text = entry.message,
                            fontFamily = FontFamily.Monospace,
                            fontSize = 12.sp,
                        )
                    }
                }
            }
        }
    }
}

@Composable
private fun ToggleRow(
    title: String,
    subtitle: String,
    checked: Boolean,
    enabled: Boolean = true,
    onCheckedChange: (Boolean) -> Unit,
) {
    Row(
        modifier = Modifier
            .fillMaxWidth()
            .padding(vertical = 8.dp),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.SpaceBetween,
    ) {
        Column(modifier = Modifier.weight(1f).padding(end = 12.dp)) {
            Text(title, style = MaterialTheme.typography.bodyLarge, fontWeight = FontWeight.Medium)
            Text(
                subtitle,
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
        }
        Switch(
            checked = checked,
            enabled = enabled,
            onCheckedChange = onCheckedChange,
        )
    }
}
