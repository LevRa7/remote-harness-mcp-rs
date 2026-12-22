package dev.rhm.node.service

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import android.net.wifi.WifiManager
import android.os.Build
import android.os.IBinder
import android.os.PowerManager
import androidx.core.app.NotificationCompat
import androidx.core.app.ServiceCompat
import androidx.core.content.ContextCompat
import dev.rhm.node.MainActivity
import dev.rhm.node.bridge.NodeStatus
import dev.rhm.node.bridge.RhmEngineBridge
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import kotlinx.coroutines.flow.collectLatest
import kotlinx.coroutines.launch

class RhmForegroundService : Service() {

    private val serviceScope = CoroutineScope(SupervisorJob() + Dispatchers.Main.immediate)
    private var observerJob: Job? = null
    private var isInForeground = false
    private var hasStartedEngine = false
    private var hasObservedActiveState = false
    private var wakeLock: PowerManager.WakeLock? = null
    private var wifiLock: WifiManager.WifiLock? = null

    override fun onCreate() {
        super.onCreate()
        RhmEngineBridge.init(applicationContext)
        createNotificationChannel()
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        // Always promote to foreground immediately when launched via startForegroundService()
        // so Android never throws ForegroundServiceDidNotStartInTimeException.
        ensureForeground()

        when (intent?.action) {
            ACTION_STOP -> {
                hasStartedEngine = false
                hasObservedActiveState = false
                RhmEngineBridge.stop()
                stopSelfCleanly()
                return START_NOT_STICKY
            }
            ACTION_TOGGLE_READ_ONLY -> {
                val next = !RhmEngineBridge.state.value.readOnly
                RhmEngineBridge.setReadOnly(next)
                updateNotification()
                return START_STICKY
            }
            ACTION_TOGGLE_PAUSE -> {
                val next = !RhmEngineBridge.state.value.paused
                RhmEngineBridge.setPaused(next)
                updateNotification()
                return START_STICKY
            }
            else -> {
                acquireLocks()
                hasStartedEngine = true
                hasObservedActiveState = false
                RhmEngineBridge.start(applicationContext)
                if (RhmEngineBridge.state.value.status != NodeStatus.STOPPED) {
                    hasObservedActiveState = true
                }
                observeNodeState()
                updateNotification()
                return START_STICKY
            }
        }
    }

    override fun onDestroy() {
        observerJob?.cancel()
        RhmEngineBridge.stop()
        RhmEngineBridge.shutdownDeviceBridge()
        releaseLocks()
        isInForeground = false
        serviceScope.cancel()
        super.onDestroy()
    }

    override fun onBind(intent: Intent?): IBinder? = null

    private fun ensureForeground() {
        if (isInForeground) return
        val fgsType = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
            ServiceInfo.FOREGROUND_SERVICE_TYPE_DATA_SYNC
        } else {
            0
        }
        ServiceCompat.startForeground(this, NOTIFICATION_ID, buildNotification(), fgsType)
        isInForeground = true
    }

    private fun stopSelfCleanly() {
        observerJob?.cancel()
        observerJob = null
        releaseLocks()
        if (isInForeground) {
            ServiceCompat.stopForeground(this, ServiceCompat.STOP_FOREGROUND_REMOVE)
            isInForeground = false
        }
        stopSelf()
    }

    private fun observeNodeState() {
        if (observerJob != null) return
        observerJob = serviceScope.launch {
            RhmEngineBridge.state.collectLatest { state ->
                if (isInForeground) {
                    updateNotification()
                }
                if (state.status != NodeStatus.STOPPED) {
                    hasObservedActiveState = true
                } else if (hasStartedEngine && hasObservedActiveState) {
                    hasStartedEngine = false
                    hasObservedActiveState = false
                    stopSelfCleanly()
                }
            }
        }
    }

    private fun acquireLocks() {
        if (wakeLock?.isHeld != true) {
            val pm = getSystemService(POWER_SERVICE) as PowerManager
            wakeLock = pm.newWakeLock(
                PowerManager.PARTIAL_WAKE_LOCK,
                "RemoteHarnessMCP::NodeWakeLock"
            ).apply {
                setReferenceCounted(false)
                acquire(WAKE_LOCK_TIMEOUT_MS)
            }
        }
        if (wifiLock?.isHeld != true) {
            val wm = applicationContext.getSystemService(WIFI_SERVICE) as WifiManager
            val lockMode = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
                WifiManager.WIFI_MODE_FULL_LOW_LATENCY
            } else {
                @Suppress("DEPRECATION")
                WifiManager.WIFI_MODE_FULL_HIGH_PERF
            }
            wifiLock = wm.createWifiLock(lockMode, "RemoteHarnessMCP::NodeWifiLock").apply {
                setReferenceCounted(false)
                acquire()
            }
        }
    }

    private fun releaseLocks() {
        wakeLock?.let { if (it.isHeld) it.release() }
        wakeLock = null
        wifiLock?.let { if (it.isHeld) it.release() }
        wifiLock = null
    }

    private fun createNotificationChannel() {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
            val channel = NotificationChannel(
                CHANNEL_ID,
                "Remote Harness MCP Node",
                NotificationManager.IMPORTANCE_LOW
            ).apply {
                description = "Keeps the local MCP server and tunnel active in the background"
                setShowBadge(false)
                lockscreenVisibility = Notification.VISIBILITY_SECRET
            }
            val nm = getSystemService(NotificationManager::class.java)
            nm.createNotificationChannel(channel)
        }
    }

    private fun updateNotification() {
        val nm = getSystemService(NotificationManager::class.java)
        nm.notify(NOTIFICATION_ID, buildNotification())
    }

    private fun buildNotification(): Notification {
        val state = RhmEngineBridge.state.value
        val openAppIntent = PendingIntent.getActivity(
            this,
            0,
            Intent(this, MainActivity::class.java),
            PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT
        )
        val stopIntent = PendingIntent.getService(
            this,
            1,
            Intent(this, RhmForegroundService::class.java).setAction(ACTION_STOP),
            PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT
        )
        val roIntent = PendingIntent.getService(
            this,
            2,
            Intent(this, RhmForegroundService::class.java).setAction(ACTION_TOGGLE_READ_ONLY),
            PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT
        )
        val pauseIntent = PendingIntent.getService(
            this,
            3,
            Intent(this, RhmForegroundService::class.java).setAction(ACTION_TOGGLE_PAUSE),
            PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT
        )

        val subtitle = when (state.status) {
            NodeStatus.RUNNING -> state.publicUrl ?: state.localUrl ?: "Listening on :${state.port}"
            NodeStatus.STARTING -> "Connecting ${state.tunnelMode.label}..."
            NodeStatus.ERROR -> state.lastError ?: "Error"
            NodeStatus.STOPPED -> "Stopped"
        }
        val modeTag = buildString {
            append(if (state.readOnly) "Read-Only" else "Full")
            if (state.paused) append(" • Paused")
        }

        val roAction = NotificationCompat.Action.Builder(
            0,
            if (state.readOnly) "Allow Writes" else "Read-Only",
            roIntent
        ).setAuthenticationRequired(true).build()
        val pauseAction = NotificationCompat.Action.Builder(
            0,
            if (state.paused) "Resume" else "Pause",
            pauseIntent
        ).setAuthenticationRequired(true).build()
        val stopAction = NotificationCompat.Action.Builder(
            0,
            "Stop",
            stopIntent
        ).setAuthenticationRequired(true).build()

        return NotificationCompat.Builder(this, CHANNEL_ID)
            .setSmallIcon(android.R.drawable.stat_sys_upload_done)
            .setContentTitle("${state.serverName} ($modeTag)")
            .setContentText(subtitle)
            .setVisibility(NotificationCompat.VISIBILITY_SECRET)
            .setOngoing(state.status == NodeStatus.RUNNING || state.status == NodeStatus.STARTING)
            .setContentIntent(openAppIntent)
            .addAction(roAction)
            .addAction(pauseAction)
            .addAction(stopAction)
            .build()
    }

    companion object {
        private const val CHANNEL_ID = "rhm_node_channel"
        private const val NOTIFICATION_ID = 4201
        private const val WAKE_LOCK_TIMEOUT_MS = 12L * 60L * 60L * 1000L
        const val ACTION_START = "dev.rhm.node.action.START"
        const val ACTION_STOP = "dev.rhm.node.action.STOP"
        const val ACTION_TOGGLE_READ_ONLY = "dev.rhm.node.action.TOGGLE_READ_ONLY"
        const val ACTION_TOGGLE_PAUSE = "dev.rhm.node.action.TOGGLE_PAUSE"

        fun startService(context: Context) {
            val intent = Intent(context, RhmForegroundService::class.java).setAction(ACTION_START)
            ContextCompat.startForegroundService(context, intent)
        }

        fun stopService(context: Context) {
            val intent = Intent(context, RhmForegroundService::class.java).setAction(ACTION_STOP)
            context.startService(intent)
        }
    }
}
