package dev.rhm.node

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
        val intent = CustomTabsIntent.Builder()
            .setShowTitle(true)
            .build()
        intent.launchUrl(this, Uri.parse(url))
    }
}
