package org.mobileterm.debian

import android.app.Application
import android.system.Os
import java.io.File
import org.mobileterm.debian.data.SessionStore

class MobileTermApp : Application() {
    override fun onCreate() {
        super.onCreate()
        installFont("DejaVuSansMono.ttf", "MTERM_FONT_PATH")
        installFont("NotoColorEmoji.ttf", "MTERM_EMOJI_FONT_PATH")
    }

    private fun installFont(name: String, variable: String) {
        val font = File(filesDir, name)
        runCatching {
            val updated = packageManager.getPackageInfo(packageName, 0).lastUpdateTime
            if (!font.exists() || font.lastModified() < updated) {
                val tmp = File(filesDir, "$name.tmp")
                assets.open(name).use { from -> tmp.outputStream().use { from.copyTo(it) } }
                tmp.renameTo(font)
            }
            Os.setenv(variable, font.path, true)
        }
    }

    val store by lazy { SessionStore(this) }
}
