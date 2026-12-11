package dev.rhm.node.bridge

import android.Manifest
import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.content.pm.PackageManager
import android.graphics.ImageFormat
import android.hardware.Sensor
import android.hardware.SensorManager
import android.hardware.camera2.CameraCaptureSession
import android.hardware.camera2.CameraCharacteristics
import android.hardware.camera2.CameraDevice
import android.hardware.camera2.CameraManager
import android.hardware.camera2.CaptureFailure
import android.hardware.camera2.CaptureRequest
import android.hardware.camera2.params.OutputConfiguration
import android.hardware.camera2.params.SessionConfiguration
import android.location.Location
import android.location.LocationManager
import android.media.AudioManager
import android.media.ImageReader
import android.media.MediaRecorder
import android.net.ConnectivityManager
import android.net.NetworkCapabilities
import android.net.Uri
import android.os.BatteryManager
import android.os.Build
import android.os.Environment
import android.os.Handler
import android.os.HandlerThread
import android.os.Looper
import android.os.StatFs
import android.os.VibrationEffect
import android.os.Vibrator
import android.os.VibratorManager
import android.provider.CallLog
import android.provider.ContactsContract
import android.provider.ContactsContract.CommonDataKinds.Phone
import android.provider.Settings
import android.provider.Telephony
import android.speech.tts.TextToSpeech
import android.telephony.SmsManager
import android.widget.Toast
import androidx.core.content.ContextCompat
import dev.rhm.node.service.RhmAccessibilityService
import org.json.JSONArray
import org.json.JSONObject
import java.io.File
import java.text.SimpleDateFormat
import java.util.Date
import java.util.Locale
import java.util.TimeZone
import java.util.concurrent.CountDownLatch
import java.util.concurrent.Executors
import java.util.concurrent.ScheduledExecutorService
import java.util.concurrent.ScheduledFuture
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean
import kotlin.math.roundToLong

/**
 * Native Android implementation of the UniFFI `AndroidDeviceBridge` contract.
 *
 * Every entry point accepts the JSON object produced by the Rust host and returns
 * JSON. Android failures (missing hardware, denied permission, vendor bugs) are
 * translated into structured JSON instead of escaping into the foreground service.
 */
class AndroidDeviceBridgeImpl(private val context: Context) {

    private val appContext: Context = context.applicationContext ?: context

    @Volatile
    private var tts: TextToSpeech? = null

    @Volatile
    private var ttsReady: Boolean = false

    private val ttsLock = Any()
    private val cameraLock = Any()
    private val micLock = Any()

    private val micScheduler: ScheduledExecutorService =
        Executors.newSingleThreadScheduledExecutor { runnable ->
            Thread(runnable, "rhm-mic-timer").apply { isDaemon = true }
        }

    private var mediaRecorder: MediaRecorder? = null
    private var micRecordingActive: Boolean = false
    private var micRecordingPath: String? = null
    private var micRecordingStartedAt: Long = 0L
    private var micRecordingMaxSeconds: Int = 0
    private var micAutoStopFuture: ScheduledFuture<*>? = null

    /**
     * Releases any active recording, scheduled timer, or TTS resources held by this bridge.
     * Safe to call multiple times.
     */
    fun shutdown() {
        synchronized(micLock) {
            stopRecorderLocked()
            micRecordingPath = null
            micRecordingStartedAt = 0L
            micRecordingMaxSeconds = 0
        }
        try {
            micScheduler.shutdownNow()
        } catch (_: Exception) {
        }
        synchronized(ttsLock) {
            val engine = tts
            tts = null
            ttsReady = false
            if (engine != null) {
                try {
                    engine.stop()
                } catch (_: Exception) {
                }
                try {
                    engine.shutdown()
                } catch (_: Exception) {
                }
            }
        }
    }

    // ------------------------------------------------------------------
    // device_info
    // ------------------------------------------------------------------

    fun deviceInfo(argsJson: String): String {
        return try {
            val args = parseArgs(argsJson)
            val section = args.optString("section", "summary")
                .trim()
                .lowercase(Locale.US)
                .ifBlank { "summary" }

            val result = when (section) {
                "summary" -> summarySection()
                "all" -> allSections()
                "device" -> deviceSection()
                "battery" -> batterySection()
                "network" -> networkSection()
                "locale" -> localeSection()
                "time" -> timeSection()
                "storage" -> storageSection()
                "cameras" -> camerasSection()
                "sensors" -> sensorsSection()
                else -> unavailable("unsupported section: $section")
            }
            result.toString()
        } catch (error: Exception) {
            errorResult(error)
        }
    }

    private fun deviceSection(): JSONObject {
        return try {
            JSONObject()
                .put("available", true)
                .put("source", SOURCE_ANDROID_SDK)
                .put("manufacturer", Build.MANUFACTURER ?: "unknown")
                .put("model", Build.MODEL ?: "unknown")
                .put("brand", Build.BRAND ?: "unknown")
                .put("device", Build.DEVICE ?: "unknown")
                .put("product", Build.PRODUCT ?: "unknown")
                .put("hardware", Build.HARDWARE ?: "unknown")
                .put("sdk_int", Build.VERSION.SDK_INT)
                .put("release", Build.VERSION.RELEASE ?: "unknown")
        } catch (error: Exception) {
            unavailable(error.describe())
        }
    }

    private fun batterySection(): JSONObject {
        return try {
            val batteryManager =
                appContext.getSystemService(Context.BATTERY_SERVICE) as? BatteryManager
            val batteryIntent = try {
                appContext.registerReceiver(null, IntentFilter(Intent.ACTION_BATTERY_CHANGED))
            } catch (_: Exception) {
                null
            }

            var level = batteryManager
                ?.getIntProperty(BatteryManager.BATTERY_PROPERTY_CAPACITY) ?: -1
            if (level !in 0..100 && batteryIntent != null) {
                val rawLevel = batteryIntent.getIntExtra(BatteryManager.EXTRA_LEVEL, -1)
                val scale = batteryIntent.getIntExtra(BatteryManager.EXTRA_SCALE, -1)
                if (rawLevel >= 0 && scale > 0) {
                    level = ((rawLevel.toDouble() / scale.toDouble()) * 100.0)
                        .roundToLong()
                        .toInt()
                }
            }

            val statusCode = batteryIntent?.getIntExtra(BatteryManager.EXTRA_STATUS, -1) ?: -1
            val status = when (statusCode) {
                BatteryManager.BATTERY_STATUS_CHARGING -> "charging"
                BatteryManager.BATTERY_STATUS_FULL -> "full"
                BatteryManager.BATTERY_STATUS_DISCHARGING -> "discharging"
                BatteryManager.BATTERY_STATUS_NOT_CHARGING -> "not_charging"
                else -> "unknown"
            }
            val charging = batteryManager?.isCharging
                ?: (statusCode == BatteryManager.BATTERY_STATUS_CHARGING ||
                    statusCode == BatteryManager.BATTERY_STATUS_FULL)

            val temperatureTenths = batteryIntent
                ?.getIntExtra(BatteryManager.EXTRA_TEMPERATURE, Int.MIN_VALUE)
                ?: Int.MIN_VALUE
            val temperature = if (temperatureTenths == Int.MIN_VALUE) {
                -1.0
            } else {
                temperatureTenths / 10.0
            }

            if (batteryManager == null && batteryIntent == null) {
                return unavailable("battery information unavailable")
            }

            JSONObject()
                .put("available", true)
                .put("source", SOURCE_ANDROID_SDK)
                .put("level", if (level in 0..100) level else -1)
                .put("isCharging", charging)
                .put("status", status)
                .put("temperature", temperature)
        } catch (error: Exception) {
            unavailable(error.describe())
        }
    }

    private fun networkSection(): JSONObject {
        return try {
            val connectivityManager =
                appContext.getSystemService(Context.CONNECTIVITY_SERVICE) as? ConnectivityManager
                    ?: return unavailable("connectivity service unavailable")

            val activeNetwork = connectivityManager.activeNetwork
            val capabilities = activeNetwork?.let {
                connectivityManager.getNetworkCapabilities(it)
            }

            val transports = JSONArray()
            var transport = "none"
            if (capabilities != null) {
                if (capabilities.hasTransport(NetworkCapabilities.TRANSPORT_WIFI)) {
                    transports.put("wifi")
                    if (transport == "none") transport = "wifi"
                }
                if (capabilities.hasTransport(NetworkCapabilities.TRANSPORT_CELLULAR)) {
                    transports.put("cellular")
                    if (transport == "none") transport = "cellular"
                }
                if (capabilities.hasTransport(NetworkCapabilities.TRANSPORT_ETHERNET)) {
                    transports.put("ethernet")
                    if (transport == "none") transport = "ethernet"
                }
                if (capabilities.hasTransport(NetworkCapabilities.TRANSPORT_VPN)) {
                    transports.put("vpn")
                    if (transport == "none") transport = "vpn"
                }
            }

            JSONObject()
                .put("available", true)
                .put("source", SOURCE_ANDROID_SDK)
                .put("connected", capabilities != null)
                .put("transport", transport)
                .put("type", transport)
                .put("transports", transports)
                .put(
                    "validated",
                    capabilities?.hasCapability(NetworkCapabilities.NET_CAPABILITY_VALIDATED)
                        ?: false
                )
                .put(
                    "metered",
                    capabilities != null &&
                        !capabilities.hasCapability(NetworkCapabilities.NET_CAPABILITY_NOT_METERED)
                )
        } catch (error: Exception) {
            unavailable(error.describe())
        }
    }

    private fun localeSection(): JSONObject {
        return try {
            val locale = Locale.getDefault()
            JSONObject()
                .put("available", true)
                .put("source", SOURCE_ANDROID_SDK)
                .put("language", locale.language)
                .put("country", locale.country)
                .put("variant", locale.variant)
                .put("tag", locale.toLanguageTag())
                .put("display_name", locale.displayName)
                .put("display_language", locale.getDisplayLanguage(locale))
                .put("display_country", locale.getDisplayCountry(locale))
        } catch (error: Exception) {
            unavailable(error.describe())
        }
    }

    private fun timeSection(): JSONObject {
        return try {
            val zone = TimeZone.getDefault()
            val now = System.currentTimeMillis()
            JSONObject()
                .put("available", true)
                .put("source", SOURCE_ANDROID_SDK)
                .put("timezone", zone.id)
                .put(
                    "timezone_display_name",
                    zone.getDisplayName(false, TimeZone.LONG, Locale.getDefault())
                )
                .put("offset_minutes", zone.getOffset(now) / 60_000)
                .put(
                    "current_time",
                    SimpleDateFormat("yyyy-MM-dd'T'HH:mm:ss", Locale.US).apply {
                        timeZone = zone
                    }.format(Date(now))
                )
                .put("epoch_millis", now)
        } catch (error: Exception) {
            unavailable(error.describe())
        }
    }

    private fun storageSection(): JSONObject {
        return try {
            val statFs = StatFs(Environment.getDataDirectory().path)
            val totalBytes = statFs.blockCountLong * statFs.blockSizeLong
            val freeBytes = statFs.availableBlocksLong * statFs.blockSizeLong
            JSONObject()
                .put("available", true)
                .put("source", SOURCE_ANDROID_SDK)
                .put("total_gb", bytesToGigabytes(totalBytes))
                .put("free_gb", bytesToGigabytes(freeBytes))
                .put("total_bytes", totalBytes)
                .put("free_bytes", freeBytes)
        } catch (error: Exception) {
            unavailable(error.describe())
        }
    }

    private fun camerasSection(): JSONObject {
        return try {
            val cameraManager =
                appContext.getSystemService(Context.CAMERA_SERVICE) as? CameraManager
                    ?: return unavailable("camera service unavailable")

            val cameras = JSONArray()
            for (cameraId in cameraManager.cameraIdList) {
                val characteristics = cameraManager.getCameraCharacteristics(cameraId)
                val facing = when (characteristics.get(CameraCharacteristics.LENS_FACING)) {
                    CameraCharacteristics.LENS_FACING_FRONT -> "front"
                    CameraCharacteristics.LENS_FACING_BACK -> "back"
                    CameraCharacteristics.LENS_FACING_EXTERNAL -> "external"
                    else -> "unknown"
                }
                val hasFlash =
                    characteristics.get(CameraCharacteristics.FLASH_INFO_AVAILABLE) == true
                cameras.put(
                    JSONObject()
                        .put("id", cameraId)
                        .put("facing", facing)
                        .put("has_flash", hasFlash)
                )
            }

            JSONObject()
                .put("available", true)
                .put("source", SOURCE_ANDROID_SDK)
                .put("count", cameras.length())
                .put("cameras", cameras)
        } catch (error: Exception) {
            unavailable(error.describe())
        }
    }

    private fun sensorsSection(): JSONObject {
        return try {
            val sensorManager =
                appContext.getSystemService(Context.SENSOR_SERVICE) as? SensorManager
                    ?: return unavailable("sensor service unavailable")

            val sensors = JSONArray()
            for (sensor in sensorManager.getSensorList(Sensor.TYPE_ALL)) {
                sensors.put(
                    JSONObject()
                        .put("name", sensor.name ?: "unknown")
                        .put("vendor", sensor.vendor ?: "unknown")
                        .put("type", sensor.type)
                        .put("type_name", sensor.stringType ?: "unknown")
                        .put("version", sensor.version)
                        .put("power_ma", sensor.power.toDouble())
                        .put("max_range", sensor.maximumRange.toDouble())
                        .put("resolution", sensor.resolution.toDouble())
                )
            }

            JSONObject()
                .put("available", true)
                .put("source", SOURCE_ANDROID_SDK)
                .put("count", sensors.length())
                .put("sensors", sensors)
        } catch (error: Exception) {
            unavailable(error.describe())
        }
    }

    private fun summarySection(): JSONObject {
        return try {
            val device = deviceSection()
            val battery = batterySection()
            val network = networkSection()
            val locale = localeSection()
            val time = timeSection()
            val storage = storageSection()
            val cameras = camerasSection()
            val sensors = sensorsSection()

            JSONObject()
                .put("available", true)
                .put("source", SOURCE_ANDROID_SDK)
                .put("manufacturer", device.optString("manufacturer", "unknown"))
                .put("model", device.optString("model", "unknown"))
                .put("brand", device.optString("brand", "unknown"))
                .put("sdk_int", device.optInt("sdk_int", Build.VERSION.SDK_INT))
                .put("release", device.optString("release", Build.VERSION.RELEASE ?: "unknown"))
                .put("battery_level", battery.optInt("level", -1))
                .put("is_charging", battery.optBoolean("isCharging", false))
                .put("battery_status", battery.optString("status", "unknown"))
                .put("network_type", network.optString("transport", "none"))
                .put("locale", locale.optString("tag", Locale.getDefault().toLanguageTag()))
                .put("timezone", time.optString("timezone", TimeZone.getDefault().id))
                .put("total_gb", storage.optDouble("total_gb", 0.0))
                .put("free_gb", storage.optDouble("free_gb", 0.0))
                .put("camera_count", cameras.optInt("count", 0))
                .put("sensor_count", sensors.optInt("count", 0))
        } catch (error: Exception) {
            unavailable(error.describe())
        }
    }

    private fun allSections(): JSONObject {
        return try {
            JSONObject()
                .put("available", true)
                .put("source", SOURCE_ANDROID_SDK)
                .put("device", deviceSection())
                .put("battery", batterySection())
                .put("network", networkSection())
                .put("locale", localeSection())
                .put("time", timeSection())
                .put("storage", storageSection())
                .put("cameras", camerasSection())
                .put("sensors", sensorsSection())
        } catch (error: Exception) {
            unavailable(error.describe())
        }
    }

    // ------------------------------------------------------------------
    // device_control
    // ------------------------------------------------------------------

    fun deviceControl(argsJson: String): String {
        return try {
            val args = parseArgs(argsJson)
            val action = args.optString("action", "")
                .trim()
                .lowercase(Locale.US)

            val result = when (action) {
                "torch" -> torchAction(args)
                "vibrate" -> vibrateAction(args)
                "volume_get" -> volumeAction(args, setVolume = false)
                "volume" -> volumeAction(args, setVolume = true)
                "brightness" -> brightnessAction(args)
                "clipboard_get" -> clipboardGetAction()
                "clipboard_set" -> clipboardSetAction(args)
                "toast" -> toastAction(args)
                "notify" -> notifyAction(args)
                "notify_list" -> notifyListAction()
                "tts_speak" -> ttsSpeakAction(args)
                else -> errorObject("unsupported action: $action")
            }
            result.toString()
        } catch (error: Exception) {
            errorResult(error)
        }
    }

    private fun torchAction(args: JSONObject): JSONObject {
        return try {
            if (!hasPermission(Manifest.permission.CAMERA)) {
                return errorObject("camera permission not granted")
            }
            val cameraManager =
                appContext.getSystemService(Context.CAMERA_SERVICE) as? CameraManager
                    ?: return errorObject("camera service unavailable")

            val cameraId = cameraManager.cameraIdList.firstOrNull { id ->
                try {
                    cameraManager.getCameraCharacteristics(id)
                        .get(CameraCharacteristics.FLASH_INFO_AVAILABLE) == true
                } catch (_: Exception) {
                    false
                }
            } ?: return errorObject("no camera with flash available")

            val on = args.optBoolean("on", false)
            cameraManager.setTorchMode(cameraId, on)
            okObject()
                .put("action", "torch")
                .put("on", on)
                .put("camera_id", cameraId)
        } catch (error: Exception) {
            errorObject(error.describe())
        }
    }

    private fun vibrateAction(args: JSONObject): JSONObject {
        return try {
            val duration = args.optLong("value", 200L).coerceIn(1L, 10_000L)
            val vibrator = obtainVibrator()
                ?: return errorObject("vibrator unavailable")
            if (!vibrator.hasVibrator()) {
                return errorObject("device has no vibrator")
            }
            vibrator.vibrate(
                VibrationEffect.createOneShot(duration, VibrationEffect.DEFAULT_AMPLITUDE)
            )
            okObject().put("action", "vibrate").put("value", duration)
        } catch (error: Exception) {
            errorObject(error.describe())
        }
    }

    private fun obtainVibrator(): Vibrator? {
        return if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
            (appContext.getSystemService(Context.VIBRATOR_MANAGER_SERVICE) as? VibratorManager)
                ?.defaultVibrator
        } else {
            @Suppress("DEPRECATION")
            appContext.getSystemService(Context.VIBRATOR_SERVICE) as? Vibrator
        }
    }

    private fun volumeAction(args: JSONObject, setVolume: Boolean): JSONObject {
        return try {
            val streamName = args.optString("stream", "music")
                .trim()
                .lowercase(Locale.US)
                .ifBlank { "music" }
            val stream = audioStream(streamName)
                ?: return errorObject("unsupported stream: $streamName")
            val audioManager =
                appContext.getSystemService(Context.AUDIO_SERVICE) as? AudioManager
                    ?: return errorObject("audio service unavailable")

            val max = audioManager.getStreamMaxVolume(stream)
            if (!setVolume) {
                return okObject()
                    .put("action", "volume_get")
                    .put("stream", streamName)
                    .put("value", audioManager.getStreamVolume(stream))
                    .put("max", max)
            }

            val requested = args.optInt("value", audioManager.getStreamVolume(stream))
            val value = requested.coerceIn(0, max)
            audioManager.setStreamVolume(stream, value, 0)
            okObject()
                .put("action", "volume")
                .put("stream", streamName)
                .put("value", value)
                .put("max", max)
        } catch (error: Exception) {
            errorObject(error.describe())
        }
    }

    private fun brightnessAction(args: JSONObject): JSONObject {
        return try {
            val rawValue = if (args.has("value") && !args.isNull("value")) {
                args.opt("value")
            } else {
                null
            }
            val rawText = rawValue?.toString()?.trim().orEmpty()
            if (rawValue == null || rawText.isEmpty()) {
                val current = Settings.System.getInt(
                    appContext.contentResolver,
                    Settings.System.SCREEN_BRIGHTNESS,
                    -1
                )
                val percent = if (current in 0..255) {
                    ((current / 255.0) * 100.0).roundToLong().toInt()
                } else {
                    -1
                }
                return okObject()
                    .put("action", "brightness")
                    .put("value", current)
                    .put("percent", percent)
                    .put("max", 255)
            }

            if (!Settings.System.canWrite(appContext)) {
                return errorObject(
                    "permission denied: WRITE_SETTINGS not granted (enable Modify system settings for this app)"
                )
            }

            val brightness = if (rawText.endsWith("%")) {
                val pct = rawText.removeSuffix("%").trim().toDoubleOrNull()
                    ?: return errorObject("invalid brightness percentage: $rawText")
                ((pct.coerceIn(0.0, 100.0) / 100.0) * 255.0).roundToLong().toInt().coerceIn(0, 255)
            } else {
                val num = when (rawValue) {
                    is Number -> rawValue.toDouble()
                    else -> rawText.toDoubleOrNull()
                } ?: return errorObject("invalid brightness value: $rawText")
                num.roundToLong().toInt().coerceIn(0, 255)
            }

            Settings.System.putInt(
                appContext.contentResolver,
                Settings.System.SCREEN_BRIGHTNESS_MODE,
                Settings.System.SCREEN_BRIGHTNESS_MODE_MANUAL
            )
            Settings.System.putInt(
                appContext.contentResolver,
                Settings.System.SCREEN_BRIGHTNESS,
                brightness
            )
            val percent = ((brightness / 255.0) * 100.0).roundToLong().toInt()
            okObject()
                .put("action", "brightness")
                .put("value", brightness)
                .put("percent", percent)
                .put("max", 255)
        } catch (error: Exception) {
            errorObject(error.describe())
        }
    }

    private fun clipboardGetAction(): JSONObject {
        return try {
            withClipboardOnMainLooper { clipboardManager ->
                val clip = clipboardManager.primaryClip
                if (clip == null) {
                    val reason = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
                        "clipboard unavailable: primaryClip is null (Android 10+ blocks background clipboard reads when the app is not in the foreground, or the clipboard is empty)"
                    } else {
                        "clipboard is empty or unavailable"
                    }
                    return@withClipboardOnMainLooper errorObject(reason)
                }
                if (clip.itemCount == 0) {
                    return@withClipboardOnMainLooper errorObject(
                        "clipboard is empty"
                    )
                }
                val item = clip.getItemAt(0)
                val text = item.coerceToText(appContext)?.toString()
                    ?: item.text?.toString()
                    ?: ""
                okObject().put("action", "clipboard_get").put("text", text)
            }
        } catch (error: Exception) {
            errorObject(error.describe())
        }
    }

    private fun clipboardSetAction(args: JSONObject): JSONObject {
        return try {
            withClipboardOnMainLooper { clipboardManager ->
                val text = args.optString("text", "")
                clipboardManager.setPrimaryClip(
                    ClipData.newPlainText("rhm_device_clipboard", text)
                )
                okObject().put("action", "clipboard_set").put("length", text.length)
            }
        } catch (error: Exception) {
            errorObject(error.describe())
        }
    }

    /**
     * Runs [block] with a [ClipboardManager] on the Android main looper.
     *
     * Native calls normally arrive on Rust Tokio worker threads, which have no
     * prepared [Looper]. Clipboard operations must run on the main thread, so
     * marshal them there and wait briefly for the result. Calls that already
     * run on the main thread execute inline to avoid a deadlock.
     */
    private fun withClipboardOnMainLooper(
        block: (ClipboardManager) -> JSONObject
    ): JSONObject {
        if (Looper.myLooper() != Looper.getMainLooper()) {
            val latch = CountDownLatch(1)
            var result: JSONObject? = null
            val posted = Handler(Looper.getMainLooper()).post {
                try {
                    val clipboardManager =
                        appContext.getSystemService(Context.CLIPBOARD_SERVICE) as? ClipboardManager
                    result = if (clipboardManager == null) {
                        errorObject("clipboard service unavailable")
                    } else {
                        block(clipboardManager)
                    }
                } catch (error: Throwable) {
                    result = errorObject(error.describe())
                } finally {
                    latch.countDown()
                }
            }
            if (!posted) {
                return errorObject("unable to schedule clipboard access on main looper")
            }
            if (!latch.await(CLIPBOARD_LOOPER_TIMEOUT_MS, TimeUnit.MILLISECONDS)) {
                return errorObject("clipboard access timed out waiting for main looper")
            }
            return result ?: errorObject("clipboard access failed on main looper")
        }

        val clipboardManager =
            appContext.getSystemService(Context.CLIPBOARD_SERVICE) as? ClipboardManager
                ?: return errorObject("clipboard service unavailable")
        return block(clipboardManager)
    }

    private fun toastAction(args: JSONObject): JSONObject {
        return try {
            val text = args.optString("text", "")
            if (text.isBlank()) {
                return errorObject("text is required")
            }
            Handler(Looper.getMainLooper()).post {
                Toast.makeText(appContext, text, Toast.LENGTH_SHORT).show()
            }
            okObject().put("action", "toast")
        } catch (error: Exception) {
            errorObject(error.describe())
        }
    }

    private fun notifyAction(args: JSONObject): JSONObject {
        return try {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU &&
                !hasPermission(Manifest.permission.POST_NOTIFICATIONS)
            ) {
                return errorObject("notification permission not granted")
            }
            val notificationManager =
                appContext.getSystemService(Context.NOTIFICATION_SERVICE) as? NotificationManager
                    ?: return errorObject("notification service unavailable")

            ensureAlertChannel(notificationManager)
            val title = args.optString("title", "Remote Harness")
            val text = args.optString("text", "")
            val requestedId = args.optInt("id", DEFAULT_NOTIFICATION_ID)
            val notificationId = if (requestedId < 0) DEFAULT_NOTIFICATION_ID else requestedId

            val notification = Notification.Builder(appContext, ALERT_CHANNEL_ID)
                .setSmallIcon(android.R.drawable.stat_notify_chat)
                .setContentTitle(title)
                .setContentText(text)
                .setAutoCancel(true)
                .build()
            notificationManager.notify(notificationId, notification)
            okObject().put("action", "notify").put("id", notificationId)
        } catch (error: Exception) {
            errorObject(error.describe())
        }
    }

    private fun notifyListAction(): JSONObject {
        return try {
            val notificationManager =
                appContext.getSystemService(Context.NOTIFICATION_SERVICE) as? NotificationManager
                    ?: return errorObject("notification service unavailable")

            val notifications = JSONArray()
            for (sbn in notificationManager.activeNotifications) {
                val extras = sbn.notification?.extras
                val title = extras?.getCharSequence(Notification.EXTRA_TITLE)?.toString() ?: ""
                val text = extras?.getCharSequence(Notification.EXTRA_TEXT)?.toString()
                    ?: extras?.getCharSequence(Notification.EXTRA_BIG_TEXT)?.toString()
                    ?: ""
                notifications.put(
                    JSONObject()
                        .put("id", sbn.id)
                        .put("tag", sbn.tag ?: JSONObject.NULL)
                        .put("title", title)
                        .put("text", text)
                        .put("post_time", sbn.postTime)
                )
            }
            okObject()
                .put("action", "notify_list")
                .put("scope", "app_notifications")
                .put("count", notifications.length())
                .put("notifications", notifications)
        } catch (error: Exception) {
            errorObject(error.describe())
        }
    }

    private fun ensureAlertChannel(notificationManager: NotificationManager) {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.O) return
        if (notificationManager.getNotificationChannel(ALERT_CHANNEL_ID) != null) return
        val channel = NotificationChannel(
            ALERT_CHANNEL_ID,
            "Device alerts",
            NotificationManager.IMPORTANCE_DEFAULT
        ).apply {
            description = "Notifications posted through the Remote Harness device bridge"
        }
        notificationManager.createNotificationChannel(channel)
    }

    private fun ttsSpeakAction(args: JSONObject): JSONObject {
        return try {
            val text = args.optString("text", "")
            if (text.isBlank()) {
                return errorObject("text is required")
            }
            val engine = ensureTts()
                ?: return errorObject("text-to-speech engine unavailable")
            if (!ttsReady) {
                return errorObject("text-to-speech engine is not ready")
            }
            val result = engine.speak(
                text,
                TextToSpeech.QUEUE_FLUSH,
                null,
                "rhm-tts-${System.currentTimeMillis()}"
            )
            if (result == TextToSpeech.SUCCESS) {
                okObject().put("action", "tts_speak")
            } else {
                errorObject("text-to-speech engine failed with status $result")
            }
        } catch (error: Exception) {
            errorObject(error.describe())
        }
    }

    private fun ensureTts(): TextToSpeech? {
        synchronized(ttsLock) {
            tts?.let { return it }

            val latch = CountDownLatch(1)
            val engine = TextToSpeech(appContext) { status ->
                ttsReady = status == TextToSpeech.SUCCESS
                latch.countDown()
            }
            // Native bridge calls normally arrive on a Rust worker thread. Waiting
            // briefly for onInit makes the first speak deterministic; on the main
            // thread a wait would deadlock, so the status is reported instead.
            if (Looper.myLooper() != Looper.getMainLooper()) {
                latch.await(TTS_INIT_TIMEOUT_MS, TimeUnit.MILLISECONDS)
            }
            tts = engine
            return engine
        }
    }

    // ------------------------------------------------------------------
    // device_capture
    // ------------------------------------------------------------------

    fun deviceCapture(argsJson: String): String {
        return try {
            val args = parseArgs(argsJson)
            val action = args.optString("action", "")
                .trim()
                .lowercase(Locale.US)

            val result = when (action) {
                "camera_list" -> camerasSection()
                "camera_photo" -> cameraPhotoAction(args)
                "mic_record_start" -> micRecordStartAction(args)
                "mic_record_stop" -> micRecordStopAction()
                "mic_record_status" -> micRecordStatusAction()
                "location" -> locationSection()
                "screen_capture", "screenshot" -> screenCaptureAction(args)
                else -> unavailable("capture action not available in this build: $action")
            }
            result.toString()
        } catch (error: Exception) {
            errorResult(error)
        }
    }

    private fun screenCaptureAction(args: JSONObject): JSONObject {
        val service = RhmAccessibilityService.instance
            ?: return unavailable(
                "Screen capture requires Accessibility Service: open the app -> Access tab -> enable 'Screen Capture (Accessibility)'",
            )
        val rawFormat = args.optString("format", "jpeg").trim().lowercase(Locale.US)
        val format = if (rawFormat == "png") "png" else "jpeg"
        val ext = if (format == "png") "png" else "jpg"
        val quality = args.optInt("quality", 80).coerceIn(1, 100)
        val maxSide = args.optInt("max_side", 1600).coerceAtLeast(0)
        val requestedPath = args.optString("path", "").trim()
        val outputFile = if (requestedPath.isNotEmpty()) {
            resolveSafeCaptureOutputFile(requestedPath)
                ?: return errorObject(
                    "invalid path: output must stay within allowed app or workspace directories",
                )
        } else {
            File(appContext.cacheDir, "rhm_screen_${System.currentTimeMillis()}.$ext")
        }
        return service.captureScreenshot(
            outputFile = outputFile,
            format = format,
            quality = quality,
            maxSide = maxSide,
        )
    }

    private fun resolveSafeCaptureOutputFile(requestedPath: String): File? {
        if (requestedPath.contains('\u0000')) return null
        val rawTarget = File(requestedPath)
        if (!rawTarget.isAbsolute) {
            return resolveSafeCacheOutputFile(requestedPath)
        }
        return try {
            val candidate = rawTarget.canonicalFile
            if (candidate.isDirectory || isInsideProtectedFilesSubpath(candidate)) {
                return null
            }
            val allowedDirs = buildList<File> {
                add(appContext.cacheDir)
                appContext.externalCacheDir?.let(::add)
                appContext.getExternalFilesDir(null)?.let(::add)
                runCatching { Environment.getExternalStorageDirectory() }.getOrNull()?.let(::add)
            }
            if (allowedDirs.any { dir -> isWithinDirectory(candidate, dir) }) {
                candidate
            } else {
                null
            }
        } catch (_: Exception) {
            null
        }
    }

    private fun resolveSafeCacheOutputFile(requestedPath: String): File? {
        if (requestedPath.contains('\u0000')) return null
        return try {
            val allowedDir = appContext.cacheDir.canonicalFile
            val rawTarget = File(requestedPath)
            val candidate = (if (rawTarget.isAbsolute) rawTarget else File(allowedDir, requestedPath))
                .canonicalFile
            if (!candidate.isDirectory && isWithinDirectory(candidate, allowedDir)) {
                candidate
            } else {
                null
            }
        } catch (_: Exception) {
            null
        }
    }

    private fun isWithinDirectory(candidate: File, directory: File): Boolean {
        val allowedDir = directory.canonicalFile
        val allowedPrefix = if (allowedDir.path.endsWith(File.separator)) {
            allowedDir.path
        } else {
            allowedDir.path + File.separator
        }
        return candidate.path.startsWith(allowedPrefix)
    }

    private fun isInsideProtectedFilesSubpath(candidate: File): Boolean {
        val filesDir = appContext.filesDir.canonicalFile
        val tokenFile = File(filesDir, ".mcp_token").canonicalFile
        val stateDir = File(filesDir, "tsnet-state").canonicalFile
        return candidate == tokenFile ||
            candidate == stateDir ||
            isWithinDirectory(candidate, stateDir)
    }

    private fun cameraPhotoAction(args: JSONObject): JSONObject {
        if (!hasPermission(Manifest.permission.CAMERA)) {
            return JSONObject()
                .put("available", false)
                .put("error", "permission denied: CAMERA permission not granted")
        }

        synchronized(cameraLock) {
            val cameraManager =
                appContext.getSystemService(Context.CAMERA_SERVICE) as? CameraManager
                    ?: return unavailable("camera service unavailable")

            val cameraIds = try {
                cameraManager.cameraIdList
            } catch (error: Exception) {
                return unavailable(error.describe())
            }
            if (cameraIds.isEmpty()) {
                return unavailable("no cameras available")
            }

            val requestedId = args.optString("camera_id", "").trim()
            val cameraId = if (requestedId.isNotEmpty()) {
                if (requestedId !in cameraIds) {
                    return unavailable("camera_id not found: $requestedId")
                }
                requestedId
            } else {
                cameraIds.firstOrNull { id ->
                    try {
                        cameraManager.getCameraCharacteristics(id)
                            .get(CameraCharacteristics.LENS_FACING) ==
                            CameraCharacteristics.LENS_FACING_BACK
                    } catch (_: Exception) {
                        false
                    }
                } ?: if ("0" in cameraIds) "0" else cameraIds.first()
            }

            val characteristics = try {
                cameraManager.getCameraCharacteristics(cameraId)
            } catch (error: Exception) {
                return unavailable(error.describe())
            }
            val map = characteristics.get(CameraCharacteristics.SCALER_STREAM_CONFIGURATION_MAP)
                ?: return unavailable("camera stream configuration map unavailable")
            val jpegSizes = map.getOutputSizes(ImageFormat.JPEG)
            if (jpegSizes.isNullOrEmpty()) {
                return unavailable("camera does not support JPEG output")
            }
            val chosenSize = jpegSizes
                .filter { it.width.toLong() * it.height.toLong() <= MAX_PHOTO_PIXELS }
                .maxByOrNull { it.width.toLong() * it.height.toLong() }
                ?: jpegSizes.minByOrNull { it.width.toLong() * it.height.toLong() }
                ?: return unavailable("no valid JPEG output size found")

            val handlerThread = HandlerThread("rhm-camera2-capture").apply { start() }
            val handler = Handler(handlerThread.looper)
            val imageReader = ImageReader.newInstance(
                chosenSize.width,
                chosenSize.height,
                ImageFormat.JPEG,
                2
            )

            val latch = CountDownLatch(1)
            val completed = AtomicBoolean(false)
            var capturedBytes: ByteArray? = null
            var capturedWidth = chosenSize.width
            var capturedHeight = chosenSize.height
            var captureError: String? = null
            var openedCamera: CameraDevice? = null
            var activeSession: CameraCaptureSession? = null

            fun finishWithError(message: String) {
                if (completed.compareAndSet(false, true)) {
                    captureError = message
                    latch.countDown()
                }
            }

            imageReader.setOnImageAvailableListener({ reader ->
                try {
                    val image = reader.acquireLatestImage() ?: return@setOnImageAvailableListener
                    image.use { img ->
                        val buffer = img.planes[0].buffer
                        val bytes = ByteArray(buffer.remaining())
                        buffer.get(bytes)
                        if (completed.compareAndSet(false, true)) {
                            capturedBytes = bytes
                            capturedWidth = img.width
                            capturedHeight = img.height
                            latch.countDown()
                        }
                    }
                } catch (error: Exception) {
                    finishWithError("failed to read captured image: ${error.describe()}")
                }
            }, handler)

            val stateCallback = object : CameraDevice.StateCallback() {
                override fun onOpened(camera: CameraDevice) {
                    openedCamera = camera
                    try {
                        val sessionCallback = object : CameraCaptureSession.StateCallback() {
                            override fun onConfigured(session: CameraCaptureSession) {
                                activeSession = session
                                try {
                                    val builder = camera.createCaptureRequest(
                                        CameraDevice.TEMPLATE_STILL_CAPTURE
                                    ).apply {
                                        addTarget(imageReader.surface)
                                        set(
                                            CaptureRequest.CONTROL_MODE,
                                            CaptureRequest.CONTROL_MODE_AUTO
                                        )
                                        set(
                                            CaptureRequest.CONTROL_AF_MODE,
                                            CaptureRequest.CONTROL_AF_MODE_CONTINUOUS_PICTURE
                                        )
                                        set(
                                            CaptureRequest.CONTROL_AE_MODE,
                                            CaptureRequest.CONTROL_AE_MODE_ON
                                        )
                                        set(CaptureRequest.JPEG_QUALITY, 90.toByte())
                                        characteristics.get(
                                            CameraCharacteristics.SENSOR_ORIENTATION
                                        )?.let { orientation ->
                                            set(CaptureRequest.JPEG_ORIENTATION, orientation)
                                        }
                                    }
                                    session.capture(
                                        builder.build(),
                                        object : CameraCaptureSession.CaptureCallback() {
                                            override fun onCaptureFailed(
                                                session: CameraCaptureSession,
                                                request: CaptureRequest,
                                                failure: CaptureFailure
                                            ) {
                                                finishWithError(
                                                    "camera capture failed (reason=${failure.reason})"
                                                )
                                            }
                                        },
                                        handler
                                    )
                                } catch (error: Exception) {
                                    finishWithError("camera capture request failed: ${error.describe()}")
                                }
                            }

                            override fun onConfigureFailed(session: CameraCaptureSession) {
                                finishWithError("camera capture session configuration failed")
                            }
                        }

                        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.P) {
                            val sessionConfig = SessionConfiguration(
                                SessionConfiguration.SESSION_REGULAR,
                                listOf(OutputConfiguration(imageReader.surface)),
                                { command -> handler.post(command) },
                                sessionCallback
                            )
                            camera.createCaptureSession(sessionConfig)
                        } else {
                            @Suppress("DEPRECATION")
                            camera.createCaptureSession(
                                listOf(imageReader.surface),
                                sessionCallback,
                                handler
                            )
                        }
                    } catch (error: Exception) {
                        finishWithError("failed to create camera session: ${error.describe()}")
                    }
                }

                override fun onDisconnected(camera: CameraDevice) {
                    camera.close()
                    finishWithError("camera disconnected during capture")
                }

                override fun onError(camera: CameraDevice, error: Int) {
                    camera.close()
                    finishWithError("camera device error (code=$error)")
                }
            }

            return try {
                cameraManager.openCamera(cameraId, stateCallback, handler)
                val finished = latch.await(CAMERA_CAPTURE_TIMEOUT_MS, TimeUnit.MILLISECONDS)
                val bytes = capturedBytes
                if (!finished || bytes == null) {
                    unavailable(
                        captureError ?: "camera capture timed out after ${CAMERA_CAPTURE_TIMEOUT_MS / 1000}s"
                    )
                } else {
                    val outFile = File(
                        appContext.cacheDir,
                        "rhm_photo_${System.currentTimeMillis()}.jpg"
                    )
                    outFile.writeBytes(bytes)
                    JSONObject()
                        .put("available", true)
                        .put("source", SOURCE_ANDROID_SDK)
                        .put("action", "camera_photo")
                        .put("path", outFile.absolutePath)
                        .put("size_bytes", outFile.length())
                        .put("width", capturedWidth)
                        .put("height", capturedHeight)
                        .put("camera_id", cameraId)
                }
            } catch (_: SecurityException) {
                JSONObject()
                    .put("available", false)
                    .put("error", "permission denied: CAMERA permission not granted")
            } catch (error: Exception) {
                unavailable(error.describe())
            } finally {
                try {
                    activeSession?.close()
                } catch (_: Exception) {
                }
                try {
                    openedCamera?.close()
                } catch (_: Exception) {
                }
                try {
                    imageReader.close()
                } catch (_: Exception) {
                }
                handlerThread.quitSafely()
            }
        }
    }

    private fun micRecordStartAction(args: JSONObject): JSONObject {
        if (!hasPermission(Manifest.permission.RECORD_AUDIO)) {
            return JSONObject()
                .put("available", false)
                .put("error", "permission denied: RECORD_AUDIO permission not granted")
        }

        val maxSeconds = args.optInt("seconds", DEFAULT_MIC_SECONDS)
            .coerceIn(1, MAX_MIC_SECONDS)

        synchronized(micLock) {
            if (micRecordingActive) {
                return JSONObject()
                    .put("available", false)
                    .put("error", "microphone recording is already active")
                    .put("active", true)
                    .put("path", micRecordingPath ?: JSONObject.NULL)
                    .put("started_at", micRecordingStartedAt)
                    .put("max_seconds", micRecordingMaxSeconds)
            }

            val outFile = File(
                appContext.cacheDir,
                "rhm_audio_${System.currentTimeMillis()}.m4a"
            )
            val recorder = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
                MediaRecorder(appContext)
            } else {
                @Suppress("DEPRECATION")
                MediaRecorder()
            }

            return try {
                recorder.setAudioSource(MediaRecorder.AudioSource.MIC)
                recorder.setOutputFormat(MediaRecorder.OutputFormat.MPEG_4)
                recorder.setAudioEncoder(MediaRecorder.AudioEncoder.AAC)
                recorder.setAudioSamplingRate(44_100)
                recorder.setAudioEncodingBitRate(128_000)
                recorder.setOutputFile(outFile.absolutePath)
                recorder.prepare()
                recorder.start()

                val startedAt = System.currentTimeMillis()
                mediaRecorder = recorder
                micRecordingActive = true
                micRecordingPath = outFile.absolutePath
                micRecordingStartedAt = startedAt
                micRecordingMaxSeconds = maxSeconds

                val targetPath = outFile.absolutePath
                micAutoStopFuture?.cancel(false)
                micAutoStopFuture = micScheduler.schedule({
                    synchronized(micLock) {
                        if (micRecordingActive && micRecordingPath == targetPath) {
                            stopRecorderLocked()
                        }
                    }
                }, maxSeconds.toLong(), TimeUnit.SECONDS)

                JSONObject()
                    .put("available", true)
                    .put("source", SOURCE_ANDROID_SDK)
                    .put("action", "mic_record_start")
                    .put("active", true)
                    .put("path", outFile.absolutePath)
                    .put("started_at", startedAt)
                    .put("max_seconds", maxSeconds)
            } catch (_: SecurityException) {
                releaseRecorderQuietly(recorder)
                outFile.delete()
                JSONObject()
                    .put("available", false)
                    .put("error", "permission denied: RECORD_AUDIO permission not granted")
            } catch (error: Exception) {
                releaseRecorderQuietly(recorder)
                outFile.delete()
                unavailable("failed to start microphone recording: ${error.describe()}")
            }
        }
    }

    private fun micRecordStopAction(): JSONObject {
        synchronized(micLock) {
            val wasActive = micRecordingActive
            val path = micRecordingPath
            val startedAt = micRecordingStartedAt
            val maxSeconds = micRecordingMaxSeconds

            if (wasActive) {
                stopRecorderLocked()
            }

            val sizeBytes = path?.let { File(it).takeIf(File::exists)?.length() } ?: 0L
            val durationMs = if (wasActive && startedAt > 0L) {
                (System.currentTimeMillis() - startedAt).coerceAtLeast(0L)
            } else {
                0L
            }

            return JSONObject()
                .put("available", true)
                .put("source", SOURCE_ANDROID_SDK)
                .put("action", "mic_record_stop")
                .put("active", false)
                .put("stopped", wasActive)
                .put("path", path ?: JSONObject.NULL)
                .put("size_bytes", sizeBytes)
                .put("started_at", if (startedAt > 0L) startedAt else JSONObject.NULL)
                .put("max_seconds", maxSeconds)
                .put("duration_ms", durationMs)
        }
    }

    private fun micRecordStatusAction(): JSONObject {
        synchronized(micLock) {
            val path = micRecordingPath
            val sizeBytes = path?.let { File(it).takeIf(File::exists)?.length() } ?: 0L
            val elapsedSeconds = if (micRecordingActive && micRecordingStartedAt > 0L) {
                ((System.currentTimeMillis() - micRecordingStartedAt) / 1000L).coerceAtLeast(0L)
            } else {
                0L
            }
            return JSONObject()
                .put("available", true)
                .put("source", SOURCE_ANDROID_SDK)
                .put("action", "mic_record_status")
                .put("active", micRecordingActive)
                .put("path", path ?: JSONObject.NULL)
                .put(
                    "started_at",
                    if (micRecordingStartedAt > 0L) micRecordingStartedAt else JSONObject.NULL
                )
                .put("max_seconds", micRecordingMaxSeconds)
                .put("elapsed_seconds", elapsedSeconds)
                .put("size_bytes", sizeBytes)
        }
    }

    private fun stopRecorderLocked() {
        micAutoStopFuture?.cancel(false)
        micAutoStopFuture = null
        val recorder = mediaRecorder
        mediaRecorder = null
        micRecordingActive = false
        if (recorder != null) {
            try {
                recorder.stop()
            } catch (_: RuntimeException) {
            }
            releaseRecorderQuietly(recorder)
        }
    }

    private fun releaseRecorderQuietly(recorder: MediaRecorder) {
        try {
            recorder.reset()
        } catch (_: Exception) {
        }
        try {
            recorder.release()
        } catch (_: Exception) {
        }
    }

    private fun locationSection(): JSONObject {
        return try {
            val hasFine = hasPermission(Manifest.permission.ACCESS_FINE_LOCATION)
            val hasCoarse = hasPermission(Manifest.permission.ACCESS_COARSE_LOCATION)
            if (!hasFine && !hasCoarse) {
                return JSONObject()
                    .put("available", false)
                    .put("error", "location permission not granted")
            }

            val locationManager =
                appContext.getSystemService(Context.LOCATION_SERVICE) as? LocationManager
                    ?: return unavailable("location service unavailable")

            val providers = try {
                locationManager.getProviders(true)
            } catch (_: Exception) {
                emptyList()
            }

            var best: Location? = null
            for (provider in providers) {
                val location = try {
                    locationManager.getLastKnownLocation(provider)
                } catch (_: Exception) {
                    null
                }
                if (location != null && isBetterLocation(location, best)) {
                    best = location
                }
            }

            val location = best
                ?: return unavailable("no last known location available")
            JSONObject()
                .put("available", true)
                .put("source", SOURCE_ANDROID_SDK)
                .put("latitude", location.latitude)
                .put("longitude", location.longitude)
                .put("accuracy_m", location.accuracy.toDouble())
                .put("provider", location.provider ?: "unknown")
                .put("timestamp", location.time)
        } catch (_: SecurityException) {
            JSONObject()
                .put("available", false)
                .put("error", "location permission not granted")
        } catch (error: Exception) {
            unavailable(error.describe())
        }
    }

    // ------------------------------------------------------------------
    // device_messages (PIM, gated by the in-app toggle)
    // ------------------------------------------------------------------

    fun deviceMessages(argsJson: String): String {
        return try {
            val args = parseArgs(argsJson)
            if (!RhmEngineBridge.state.value.allowPim) {
                return errorObject(
                    "PIM access disabled in app settings (Access -> PIM Access)"
                ).toString()
            }

            val action = args.optString("action", "sms_list")
                .trim()
                .lowercase(Locale.US)
                .ifBlank { "sms_list" }

            val permission = when (action) {
                "sms_list" -> Manifest.permission.READ_SMS
                "sms_send" -> Manifest.permission.SEND_SMS
                "call_log" -> Manifest.permission.READ_CALL_LOG
                "contacts" -> Manifest.permission.READ_CONTACTS
                "call" -> Manifest.permission.CALL_PHONE
                else -> return errorObject("unsupported action: $action").toString()
            }

            if (!hasPermission(permission)) {
                return errorObject(
                    "permission not granted: ${permission.removePrefix("android.permission.")}"
                ).toString()
            }

            when (action) {
                "sms_send" -> smsSendAction(args).toString()
                "call" -> callAction(args).toString()
                else -> {
                    val limit = args.optInt("limit", 10).coerceIn(1, 50)
                    val query = args.optString("query", "").trim().takeIf { it.isNotEmpty() }

                    val items = when (action) {
                        "sms_list" -> querySms(limit, query)
                        "call_log" -> queryCallLog(limit, query)
                        else -> queryContacts(limit, query)
                    }
                    items.toString()
                }
            }
        } catch (error: Exception) {
            errorResult(error)
        }
    }

    private fun smsSendAction(args: JSONObject): JSONObject {
        return try {
            val number = args.optString("number", "").trim()
            val text = args.optString("text", "")
            if (number.isEmpty()) {
                return errorObject("number is required")
            }
            if (text.isBlank()) {
                return errorObject("text is required")
            }

            val smsManager = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
                appContext.getSystemService(SmsManager::class.java)
            } else {
                @Suppress("DEPRECATION")
                SmsManager.getDefault()
            } ?: return errorObject("SMS service unavailable")

            val parts = smsManager.divideMessage(text)
            if (parts.size > 1) {
                smsManager.sendMultipartTextMessage(number, null, parts, null, null)
            } else {
                smsManager.sendTextMessage(number, null, text, null, null)
            }
            okObject()
                .put("action", "sms_send")
                .put("number", number)
                .put("parts", parts.size)
                .put("length", text.length)
        } catch (_: SecurityException) {
            errorObject("permission denied: SEND_SMS permission not granted")
        } catch (error: Exception) {
            errorObject(error.describe())
        }
    }

    private fun callAction(args: JSONObject): JSONObject {
        return try {
            val cleaned = args.optString("number", "").trim()
            if (cleaned.isEmpty()) {
                return errorObject("number is required")
            }
            if (!PHONE_NUMBER_REGEX.matches(cleaned)) {
                return errorObject("invalid phone number")
            }
            val intent = Intent(Intent.ACTION_CALL, Uri.fromParts("tel", cleaned, null)).apply {
                addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
            }
            appContext.startActivity(intent)
            okObject()
                .put("action", "call")
                .put("number", cleaned)
        } catch (_: SecurityException) {
            errorObject("permission denied: CALL_PHONE permission not granted")
        } catch (error: Exception) {
            errorObject(error.describe())
        }
    }

    private fun querySms(limit: Int, query: String?): JSONArray {
        val projection = arrayOf(
            Telephony.Sms._ID,
            Telephony.Sms.ADDRESS,
            Telephony.Sms.BODY,
            Telephony.Sms.DATE,
            Telephony.Sms.TYPE,
            Telephony.Sms.READ,
        )
        val selection = if (query == null) {
            null
        } else {
            "${Telephony.Sms.ADDRESS} LIKE ? OR ${Telephony.Sms.BODY} LIKE ?"
        }
        val selectionArgs = if (query == null) {
            null
        } else {
            arrayOf("%$query%", "%$query%")
        }

        val results = JSONArray()
        val cursor = appContext.contentResolver.query(
            Telephony.Sms.CONTENT_URI,
            projection,
            selection,
            selectionArgs,
            "${Telephony.Sms.DATE} DESC"
        ) ?: return results

        cursor.use { rows ->
            val idIndex = rows.getColumnIndexOrThrow(Telephony.Sms._ID)
            val addressIndex = rows.getColumnIndexOrThrow(Telephony.Sms.ADDRESS)
            val bodyIndex = rows.getColumnIndexOrThrow(Telephony.Sms.BODY)
            val dateIndex = rows.getColumnIndexOrThrow(Telephony.Sms.DATE)
            val typeIndex = rows.getColumnIndexOrThrow(Telephony.Sms.TYPE)
            val readIndex = rows.getColumnIndexOrThrow(Telephony.Sms.READ)

            while (rows.moveToNext() && results.length() < limit) {
                results.put(
                    JSONObject()
                        .put("id", rows.getLong(idIndex))
                        .put("address", rows.getString(addressIndex) ?: "")
                        .put("body", rows.getString(bodyIndex) ?: "")
                        .put("date", rows.getLong(dateIndex))
                        .put("type", rows.getInt(typeIndex))
                        .put("read", rows.getInt(readIndex) != 0)
                )
            }
        }
        return results
    }

    private fun queryCallLog(limit: Int, query: String?): JSONArray {
        val projection = arrayOf(
            CallLog.Calls._ID,
            CallLog.Calls.NUMBER,
            CallLog.Calls.CACHED_NAME,
            CallLog.Calls.DATE,
            CallLog.Calls.DURATION,
            CallLog.Calls.TYPE,
        )
        val selection = if (query == null) {
            null
        } else {
            "${CallLog.Calls.NUMBER} LIKE ? OR ${CallLog.Calls.CACHED_NAME} LIKE ?"
        }
        val selectionArgs = if (query == null) {
            null
        } else {
            arrayOf("%$query%", "%$query%")
        }

        val results = JSONArray()
        val cursor = appContext.contentResolver.query(
            CallLog.Calls.CONTENT_URI,
            projection,
            selection,
            selectionArgs,
            "${CallLog.Calls.DATE} DESC"
        ) ?: return results

        cursor.use { rows ->
            val idIndex = rows.getColumnIndexOrThrow(CallLog.Calls._ID)
            val numberIndex = rows.getColumnIndexOrThrow(CallLog.Calls.NUMBER)
            val nameIndex = rows.getColumnIndexOrThrow(CallLog.Calls.CACHED_NAME)
            val dateIndex = rows.getColumnIndexOrThrow(CallLog.Calls.DATE)
            val durationIndex = rows.getColumnIndexOrThrow(CallLog.Calls.DURATION)
            val typeIndex = rows.getColumnIndexOrThrow(CallLog.Calls.TYPE)

            while (rows.moveToNext() && results.length() < limit) {
                val type = rows.getInt(typeIndex)
                results.put(
                    JSONObject()
                        .put("id", rows.getLong(idIndex))
                        .put("number", rows.getString(numberIndex) ?: "")
                        .put("name", rows.getString(nameIndex) ?: "")
                        .put("date", rows.getLong(dateIndex))
                        .put("duration_seconds", rows.getLong(durationIndex))
                        .put("type", type)
                        .put("type_name", callTypeName(type))
                )
            }
        }
        return results
    }

    private fun queryContacts(limit: Int, query: String?): JSONArray {
        val projection = arrayOf(
            Phone._ID,
            Phone.CONTACT_ID,
            Phone.DISPLAY_NAME,
            Phone.NUMBER,
            Phone.TYPE,
        )
        val selection = if (query == null) {
            null
        } else {
            "(${Phone.DISPLAY_NAME} LIKE ? OR ${Phone.NUMBER} LIKE ?)"
        }
        val selectionArgs = if (query == null) {
            null
        } else {
            arrayOf("%$query%", "%$query%")
        }

        val results = JSONArray()
        val cursor = appContext.contentResolver.query(
            ContactsContract.CommonDataKinds.Phone.CONTENT_URI,
            projection,
            selection,
            selectionArgs,
            "${Phone.DISPLAY_NAME} ASC"
        ) ?: return results

        cursor.use { rows ->
            val idIndex = rows.getColumnIndexOrThrow(Phone._ID)
            val contactIdIndex = rows.getColumnIndexOrThrow(Phone.CONTACT_ID)
            val nameIndex = rows.getColumnIndexOrThrow(Phone.DISPLAY_NAME)
            val numberIndex = rows.getColumnIndexOrThrow(Phone.NUMBER)
            val typeIndex = rows.getColumnIndexOrThrow(Phone.TYPE)

            while (rows.moveToNext() && results.length() < limit) {
                results.put(
                    JSONObject()
                        .put("id", rows.getLong(idIndex))
                        .put("contact_id", rows.getLong(contactIdIndex))
                        .put("name", rows.getString(nameIndex) ?: "")
                        .put("number", rows.getString(numberIndex) ?: "")
                        .put("type", rows.getInt(typeIndex))
                )
            }
        }
        return results
    }

    // ------------------------------------------------------------------
    // Shared helpers
    // ------------------------------------------------------------------

    private fun parseArgs(argsJson: String): JSONObject {
        if (argsJson.isBlank()) return JSONObject()
        return try {
            JSONObject(argsJson)
        } catch (_: Exception) {
            JSONObject()
        }
    }

    private fun hasPermission(permission: String): Boolean {
        return ContextCompat.checkSelfPermission(appContext, permission) ==
            PackageManager.PERMISSION_GRANTED
    }

    private fun audioStream(name: String): Int? = when (name) {
        "music" -> AudioManager.STREAM_MUSIC
        "call" -> AudioManager.STREAM_VOICE_CALL
        "alarm" -> AudioManager.STREAM_ALARM
        "notification" -> AudioManager.STREAM_NOTIFICATION
        "ring" -> AudioManager.STREAM_RING
        "system" -> AudioManager.STREAM_SYSTEM
        else -> null
    }

    private fun bytesToGigabytes(bytes: Long): Double {
        val gigabytes = bytes / (1024.0 * 1024.0 * 1024.0)
        return (gigabytes * 100.0).roundToLong() / 100.0
    }

    private fun isBetterLocation(candidate: Location, current: Location?): Boolean {
        if (current == null) return true
        if (candidate.time != current.time) return candidate.time > current.time
        return candidate.accuracy < current.accuracy
    }

    private fun callTypeName(type: Int): String = when (type) {
        CallLog.Calls.INCOMING_TYPE -> "incoming"
        CallLog.Calls.OUTGOING_TYPE -> "outgoing"
        CallLog.Calls.MISSED_TYPE -> "missed"
        CallLog.Calls.VOICEMAIL_TYPE -> "voicemail"
        CallLog.Calls.REJECTED_TYPE -> "rejected"
        CallLog.Calls.BLOCKED_TYPE -> "blocked"
        else -> "unknown"
    }

    private fun okObject(): JSONObject = JSONObject().put("ok", true)

    private fun errorObject(message: String): JSONObject =
        JSONObject().put("ok", false).put("error", message)

    private fun unavailable(reason: String): JSONObject =
        JSONObject().put("available", false).put("reason", reason)

    private fun errorResult(error: Throwable): String =
        errorObject(error.describe()).toString()

    private fun Throwable.describe(): String =
        message?.takeIf { it.isNotBlank() } ?: javaClass.simpleName

    private companion object {
        const val SOURCE_ANDROID_SDK = "android_sdk"
        const val ALERT_CHANNEL_ID = "rhm_device_alerts"
        const val DEFAULT_NOTIFICATION_ID = 4202
        const val TTS_INIT_TIMEOUT_MS = 4_000L
        const val CLIPBOARD_LOOPER_TIMEOUT_MS = 3_000L
        const val CAMERA_CAPTURE_TIMEOUT_MS = 10_000L
        const val MAX_PHOTO_PIXELS = 2_500_000L
        const val DEFAULT_MIC_SECONDS = 10
        const val MAX_MIC_SECONDS = 120
        val PHONE_NUMBER_REGEX = Regex("^\\+?[0-9\\s\\-()]{3,20}$")
    }
}
