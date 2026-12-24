package org.mobileterm.debian

import android.graphics.Color
import android.os.Bundle
import android.os.PowerManager
import android.view.WindowManager
import androidx.activity.ComponentActivity
import androidx.activity.SystemBarStyle
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import org.mobileterm.debian.ui.App
import org.mobileterm.debian.ui.MobileTermTheme

class MainActivity : ComponentActivity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        // The app is always black, so the system bar icons are always light.
        val bars = SystemBarStyle.dark(Color.TRANSPARENT)
        enableEdgeToEdge(statusBarStyle = bars, navigationBarStyle = bars)
        super.onCreate(savedInstanceState)
        setRecentsScreenshotEnabled(false)
        setContent {
            MobileTermTheme {
                App(store) { awake -> updateKeepScreenOn(awake) }
            }
        }
    }

    private val store get() = (application as MobileTermApp).store

    private fun updateKeepScreenOn(requested: Boolean) {
        val pm = getSystemService(PowerManager::class.java)
        val allow = requested && (pm == null || !pm.isPowerSaveMode)
        if (allow) {
            window.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
        } else {
            window.clearFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
        }
    }

    override fun onStart() {
        super.onStart()
        store.setBackground(false)
    }

    override fun onStop() {
        if (!isChangingConfigurations) store.setBackground(true)
        super.onStop()
    }

    override fun onDestroy() {
        if (isFinishing) store.closeAll()
        super.onDestroy()
    }
}
