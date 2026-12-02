package dev.rhm.node.ui.theme

import android.os.Build
import androidx.compose.foundation.isSystemInDarkTheme
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.darkColorScheme
import androidx.compose.material3.dynamicDarkColorScheme
import androidx.compose.material3.dynamicLightColorScheme
import androidx.compose.material3.lightColorScheme
import androidx.compose.runtime.Composable
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalContext

private val DarkPalette = darkColorScheme(
    primary = Color(0xFF80CBC4),
    onPrimary = Color(0xFF003733),
    primaryContainer = Color(0xFF00504A),
    onPrimaryContainer = Color(0xFFA7F3EB),
    secondary = Color(0xFFB1CCC8),
    background = Color(0xFF0E1414),
    surface = Color(0xFF141C1C),
    surfaceVariant = Color(0xFF1E2929),
    error = Color(0xFFFFB4AB),
)

private val LightPalette = lightColorScheme(
    primary = Color(0xFF006A62),
    onPrimary = Color(0xFFFFFFFF),
    primaryContainer = Color(0xFF9DF2E7),
    onPrimaryContainer = Color(0xFF00201D),
    secondary = Color(0xFF4A6360),
    background = Color(0xFFF6FAFA),
    surface = Color(0xFFFFFFFF),
    surfaceVariant = Color(0xFFE9F0EF),
)

@Composable
fun RhmTheme(
    darkTheme: Boolean = isSystemInDarkTheme(),
    dynamicColor: Boolean = true,
    content: @Composable () -> Unit,
) {
    val context = LocalContext.current
    val colorScheme = when {
        dynamicColor && Build.VERSION.SDK_INT >= Build.VERSION_CODES.S -> {
            if (darkTheme) dynamicDarkColorScheme(context) else dynamicLightColorScheme(context)
        }
        darkTheme -> DarkPalette
        else -> LightPalette
    }

    MaterialTheme(
        colorScheme = colorScheme,
        content = content,
    )
}
