package dev.rhm.node.service

import android.accessibilityservice.AccessibilityService
import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.graphics.Bitmap
import android.os.Build
import android.provider.Settings
import android.view.Display
import android.view.accessibility.AccessibilityEvent
import androidx.annotation.RequiresApi
import org.json.JSONObject
import java.io.File
import java.io.FileOutputStream
import java.util.Locale
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import kotlin.math.roundToInt

/**
 * Minimal AccessibilityService used exclusively to capture the device screen on Android 11+
 * via [AccessibilityService.takeScreenshot].
 */
class RhmAccessibilityService : AccessibilityService() {

    override fun onServiceConnected() {
        super.onServiceConnected()
        instance = this
    }

    override fun onAccessibilityEvent(event: AccessibilityEvent?) {
        // Not used; this service only exists for on-demand screenshot capture.
    }

    override fun onInterrupt() {
        // No ongoing feedback to interrupt.
    }

    override fun onUnbind(intent: Intent?): Boolean {
        if (instance === this) {
            instance = null
        }
        return super.onUnbind(intent)
    }

    override fun onDestroy() {
        if (instance === this) {
            instance = null
        }
        super.onDestroy()
    }

    fun captureScreenshot(
        outputFile: File,
        format: String = "jpeg",
        quality: Int = 80,
        maxSide: Int = 1600,
    ): JSONObject {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.R) {
            return JSONObject()
                .put("available", false)
                .put(
                    "reason",
                    "Android 11+ (API 30) is required for AccessibilityService.takeScreenshot",
                )
        }
        return captureScreenshotApi30(outputFile, format, quality, maxSide)
    }

    @RequiresApi(Build.VERSION_CODES.R)
    private fun captureScreenshotApi30(
        outputFile: File,
        format: String,
        quality: Int,
        maxSide: Int,
    ): JSONObject {
        val latch = CountDownLatch(1)
        var capturedBitmap: Bitmap? = null
        var captureError: String? = null

        takeScreenshot(
            Display.DEFAULT_DISPLAY,
            mainExecutor,
            object : TakeScreenshotCallback {
                override fun onSuccess(result: ScreenshotResult) {
                    val hardwareBuffer = result.hardwareBuffer
                    var hardwareBitmap: Bitmap? = null
                    try {
                        hardwareBitmap = Bitmap.wrapHardwareBuffer(
                            hardwareBuffer,
                            result.colorSpace,
                        )
                        if (hardwareBitmap == null) {
                            captureError = "Bitmap.wrapHardwareBuffer returned null"
                        } else {
                            val copied = hardwareBitmap.copy(Bitmap.Config.ARGB_8888, false)
                            if (copied == null) {
                                captureError = "Failed to copy hardware bitmap to ARGB_8888"
                            } else {
                                capturedBitmap = copied
                            }
                        }
                    } catch (error: Exception) {
                        captureError = error.message?.takeIf { it.isNotBlank() }
                            ?: error.javaClass.simpleName
                    } finally {
                        hardwareBitmap?.recycle()
                        try {
                            hardwareBuffer.close()
                        } catch (_: Exception) {
                        }
                        latch.countDown()
                    }
                }

                override fun onFailure(errorCode: Int) {
                    captureError = "takeScreenshot failed (${screenshotErrorLabel(errorCode)}, code=$errorCode)"
                    latch.countDown()
                }
            },
        )

        val completed = try {
            latch.await(CAPTURE_TIMEOUT_SECONDS, TimeUnit.SECONDS)
        } catch (_: InterruptedException) {
            Thread.currentThread().interrupt()
            false
        }

        if (!completed) {
            capturedBitmap?.recycle()
            return JSONObject()
                .put("available", false)
                .put("reason", "takeScreenshot timed out after ${CAPTURE_TIMEOUT_SECONDS}s")
        }

        val sourceBitmap = capturedBitmap
        if (sourceBitmap == null) {
            return JSONObject()
                .put("available", false)
                .put("reason", captureError ?: "takeScreenshot returned no bitmap")
        }

        val normalizedFormat = when (format.trim().lowercase(Locale.US)) {
            "png" -> "png"
            else -> "jpeg"
        }
        val compressFormat = if (normalizedFormat == "png") {
            Bitmap.CompressFormat.PNG
        } else {
            Bitmap.CompressFormat.JPEG
        }
        val compressQuality = if (normalizedFormat == "png") 100 else quality.coerceIn(1, 100)

        var scaledBitmap: Bitmap? = null
        return try {
            val maxDim = maxOf(sourceBitmap.width, sourceBitmap.height)
            val finalBitmap = if (maxSide > 0 && maxDim > maxSide) {
                val scale = maxSide.toFloat() / maxDim.toFloat()
                val targetWidth = (sourceBitmap.width * scale).roundToInt().coerceAtLeast(1)
                val targetHeight = (sourceBitmap.height * scale).roundToInt().coerceAtLeast(1)
                Bitmap.createScaledBitmap(sourceBitmap, targetWidth, targetHeight, true).also {
                    if (it !== sourceBitmap) {
                        scaledBitmap = it
                    }
                }
            } else {
                sourceBitmap
            }

            outputFile.parentFile?.mkdirs()
            val saved = FileOutputStream(outputFile).use { out ->
                finalBitmap.compress(compressFormat, compressQuality, out)
            }
            if (!saved) {
                return JSONObject()
                    .put("available", false)
                    .put("reason", "Failed to encode screenshot as $normalizedFormat")
            }

            JSONObject()
                .put("ok", true)
                .put("available", true)
                .put("path", outputFile.absolutePath)
                .put("format", normalizedFormat)
                .put("width", finalBitmap.width)
                .put("height", finalBitmap.height)
                .put("bytes", outputFile.length())
                .put("source", SOURCE_ANDROID_ACCESSIBILITY)
        } catch (error: Exception) {
            JSONObject()
                .put("available", false)
                .put(
                    "reason",
                    error.message?.takeIf { it.isNotBlank() } ?: error.javaClass.simpleName,
                )
        } finally {
            scaledBitmap?.recycle()
            sourceBitmap.recycle()
        }
    }

    private fun screenshotErrorLabel(errorCode: Int): String = when (errorCode) {
        ERROR_TAKE_SCREENSHOT_INTERNAL_ERROR -> "internal_error"
        ERROR_TAKE_SCREENSHOT_NO_ACCESSIBILITY_ACCESS -> "no_accessibility_access"
        ERROR_TAKE_SCREENSHOT_INTERVAL_TIME_SHORT -> "interval_time_short"
        ERROR_TAKE_SCREENSHOT_INVALID_DISPLAY -> "invalid_display"
        ERROR_TAKE_SCREENSHOT_INVALID_WINDOW -> "invalid_window"
        6 -> "secure_window"
        else -> "unknown_error"
    }

    companion object {
        private const val CAPTURE_TIMEOUT_SECONDS = 10L
        private const val SOURCE_ANDROID_ACCESSIBILITY = "android_accessibility"

        @Volatile
        var instance: RhmAccessibilityService? = null

        fun isEnabled(context: Context): Boolean {
            if (instance != null) return true
            return try {
                val enabledServices = Settings.Secure.getString(
                    context.contentResolver,
                    Settings.Secure.ENABLED_ACCESSIBILITY_SERVICES,
                ) ?: return false
                val expected = ComponentName(context, RhmAccessibilityService::class.java)
                enabledServices.split(':').any { entry ->
                    val trimmed = entry.trim()
                    if (trimmed.isEmpty()) {
                        false
                    } else {
                        ComponentName.unflattenFromString(trimmed) == expected
                    }
                }
            } catch (_: Exception) {
                false
            }
        }
    }
}
