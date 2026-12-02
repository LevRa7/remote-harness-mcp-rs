package dev.rhm.node

import android.content.Intent
import android.net.Uri
import android.os.Bundle
import androidx.activity.ComponentActivity
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.browser.customtabs.CustomTabsIntent
import dev.rhm.node.bridge.RhmEngineBridge
import dev.rhm.node.ui.RhmApp
import dev.rhm.node.ui.theme.RhmTheme

class MainActivity : ComponentActivity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        RhmEngineBridge.init(applicationContext)
        enableEdgeToEdge()
        setContent {
            RhmTheme {
                RhmApp(onOpenAuthUrl = ::openInCustomTab)
            }
        }
    }

    private fun openInCustomTab(url: String) {
        val uri = Uri.parse(url)
        try {
            val intent = CustomTabsIntent.Builder()
                .setShowTitle(true)
                .build()
            intent.launchUrl(this, uri)
        } catch (_: Throwable) {
            try {
                startActivity(Intent(Intent.ACTION_VIEW, uri))
            } catch (_: Throwable) {
                RhmEngineBridge.appendLog("WARN", "No browser available to open: $url")
            }
        }
    }
}
