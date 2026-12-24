package org.mobileterm.debian.data

import kotlinx.coroutines.withContext
import android.os.Build
import android.content.Context
import android.graphics.Bitmap
import android.os.PowerManager
import android.os.SystemClock
import androidx.compose.ui.graphics.ImageBitmap
import androidx.compose.ui.graphics.asImageBitmap
import java.io.File
import java.nio.ByteBuffer
import java.util.UUID
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.launch
import uniffi.mterm_ffi.ProgressCallback
import uniffi.mterm_ffi.RootfsInfo
import uniffi.mterm_ffi.SessionCallback
import org.mobileterm.debian.SharedFolderProvider
import uniffi.mterm_ffi.TerminalSession
import uniffi.mterm_ffi.downloadRootfs as downloadImage
import uniffi.mterm_ffi.resetRootfs as deleteImage
import uniffi.mterm_ffi.rootfsInfo
import uniffi.mterm_ffi.setDefaultShell

private const val RESIZE_DELAY_MS = 180L

sealed interface ShellState {
    data object Starting : ShellState
    data class Running(val backend: String) : ShellState
    data class Closed(val error: String?) : ShellState
}

class ShellSessionController(
    val id: String = UUID.randomUUID().toString(),
    val title: String,
    private val dataDir: String,
    private val prootPath: String?,
    private val sharedDir: String,
    private val bundledImage: () -> String?,
    private val density: Float,
    private val powerManager: PowerManager?,
    private val scope: CoroutineScope,
    val getTextSize: () -> Int,
    val saveTextSize: (Int) -> Unit,
) {
    private val _state = MutableStateFlow<ShellState>(ShellState.Starting)
    val state: StateFlow<ShellState> = _state

    private val _clipboard = MutableStateFlow<String?>(null)
    val clipboard: StateFlow<String?> = _clipboard

    var remoteText: String? = null
        private set

    private val _frame = MutableStateFlow(0L)
    val frame: StateFlow<Long> = _frame

    var bitmap: Bitmap? = null
        private set
    var imageBitmap: ImageBitmap? = null
        private set
    val lock = Any()

    var session: TerminalSession? = null
        private set
    private var size = 0u to 0u
    private var resizing: Job? = null
    private var opening: Job? = null
    @Volatile private var generation = 0
    @Volatile private var inBackground = false
    @Volatile private var lastEmitMs = 0L

    fun setBackground(background: Boolean) {
        inBackground = background
        if (!background) _frame.value++
    }

    fun resize(width: Int, height: Int) {
        val wanted = width.coerceAtLeast(320).toUInt() to height.coerceAtLeast(240).toUInt()
        if (wanted == size) return
        size = wanted
        if (opening?.isActive == true) return
        if (session == null) {
            start()
            return
        }
        resizing?.cancel()
        resizing = scope.launch {
            delay(RESIZE_DELAY_MS)
            session?.resize(size.first, size.second)
        }
    }

    fun setTextSize(pt: Int) {
        saveTextSize(pt)
        session?.setFontSize(pt * density)
    }

    fun start() {
        session?.disconnect()
        session = null
        _state.value = ShellState.Starting
        opening?.cancel()
        opening = scope.launch {
            // Copying the image out of the APK takes a moment the first time.
            val image = withContext(Dispatchers.IO) { bundledImage() }
            open(image)
        }
    }

    private fun open(image: String?) {
        val w = size.first.coerceAtLeast(320u)
        val h = size.second.coerceAtLeast(240u)
        session = TerminalSession.open(
            dataDir = dataDir,
            prootPath = prootPath,
            imagePath = image,
            sharedDir = sharedDir,
            width = w,
            height = h,
            fontPx = getTextSize() * density,
            callback = Callback(++generation),
        )
    }

    fun clipboardTaken() {
        _clipboard.value = null
    }

    fun close() {
        opening?.cancel()
        resizing?.cancel()
        resizing = null
        generation++
        session?.disconnect()
        session = null
        synchronized(lock) {
            bitmap = null
            imageBitmap = null
        }
    }

    private fun emitFrame() {
        if (inBackground) return
        // Battery-saving frame pacing: 30 FPS normal, 15 FPS in Power Saver mode.
        val minInterval = if (powerManager?.isPowerSaveMode == true) 66L else 33L
        val now = SystemClock.elapsedRealtime()
        if (now - lastEmitMs >= minInterval) {
            lastEmitMs = now
            _frame.value++
        } else {
            scope.launch {
                delay(minInterval)
                if (!inBackground) {
                    lastEmitMs = SystemClock.elapsedRealtime()
                    _frame.value++
                }
            }
        }
    }

    private inner class Callback(private val own: Int) : SessionCallback {
        private inline fun current(block: () -> Unit) {
            if (own == generation) block()
        }

        override fun onReady(backend: String) = current { _state.value = ShellState.Running(backend) }

        override fun onResize(width: UInt, height: UInt) = current {
            val next = Bitmap.createBitmap(width.toInt(), height.toInt(), Bitmap.Config.ARGB_8888)
            next.eraseColor(android.graphics.Color.BLACK)
            synchronized(lock) {
                bitmap = next
                imageBitmap = next.asImageBitmap()
            }
            emitFrame()
        }

        override fun onRect(x: UInt, y: UInt, width: UInt, height: UInt, rgba: ByteArray) = current {
            val w = width.toInt()
            val h = height.toInt()
            if (w <= 0 || h <= 0 || rgba.size < w * h * 4) return@current
            val patch = Bitmap.createBitmap(w, h, Bitmap.Config.ARGB_8888)
            patch.copyPixelsFromBuffer(ByteBuffer.wrap(rgba))
            synchronized(lock) {
                bitmap?.let { dst ->
                    android.graphics.Canvas(dst).drawBitmap(patch, x.toFloat(), y.toFloat(), null)
                }
            }
            patch.recycle()
            emitFrame()
        }

        override fun onClipboard(text: String) = current {
            _clipboard.value = text
            remoteText = text
        }

        override fun onClosed(error: String?) = current {
            _state.value = ShellState.Closed(error)
        }
    }
}

class SessionStore(context: Context) {
    private val appContext = context.applicationContext
    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.Main.immediate)
    private val prefs = appContext.getSharedPreferences("mobileterm", Context.MODE_PRIVATE)
    private val powerManager = appContext.getSystemService(PowerManager::class.java)
    private val dataDir = File(appContext.filesDir, "debian").apply { mkdirs() }.absolutePath
    private val prootPath: String? = File(appContext.applicationInfo.nativeLibraryDir, "libproot.so")
        .takeIf { it.isFile }?.absolutePath
    private val sharedDir = SharedFolderProvider.folder(appContext).absolutePath

    private var counter = 1

    /** The Alpine image shipped in the APK, unpacked to a file for the installer; null once installed. */
    @Synchronized
    private fun bundledImage(): String? {
        val arch = if (Build.SUPPORTED_ABIS.firstOrNull() == "arm64-v8a") "arm64" else return null
        val name = "rootfs-$arch.tar.xz"
        val copy = File(appContext.cacheDir, name)
        if (rootfsInfo(dataDir).hasNativeBinaries) {
            copy.delete()
            return null
        }
        if (!copy.isFile) {
            if (name !in appContext.assets.list("").orEmpty()) return null
            val part = File(appContext.cacheDir, "$name.part")
            appContext.assets.open(name).use { input -> part.outputStream().use(input::copyTo) }
            part.renameTo(copy)
        }
        return copy.absolutePath
    }

    private val _sessions = MutableStateFlow<List<ShellSessionController>>(emptyList())
    val sessions: StateFlow<List<ShellSessionController>> = _sessions

    private val _activeId = MutableStateFlow<String?>(null)
    val activeId: StateFlow<String?> = _activeId

    private val _rootfs = MutableStateFlow(rootfsInfo(dataDir))
    val rootfs: StateFlow<RootfsInfo> = _rootfs

    private val _downloading = MutableStateFlow(false)
    val downloading: StateFlow<Boolean> = _downloading

    private val _downloadProgress = MutableStateFlow(0f)
    val downloadProgress: StateFlow<Float> = _downloadProgress

    private val _downloadStage = MutableStateFlow<String?>(null)
    val downloadStage: StateFlow<String?> = _downloadStage

    private val _downloadError = MutableStateFlow<String?>(null)
    val downloadError: StateFlow<String?> = _downloadError

    private val _keepScreenAwake = MutableStateFlow(prefs.getBoolean("keepScreenAwake", false))
    val keepScreenAwake: StateFlow<Boolean> = _keepScreenAwake

    private val _textSize = MutableStateFlow(prefs.getInt("textSize", 15))
    val textSize: StateFlow<Int> = _textSize

    init {
        newSession()
    }

    fun newSession(): ShellSessionController {
        val density = appContext.resources.displayMetrics.density
        val controller = ShellSessionController(
            title = "Alpine ${counter++}",
            dataDir = dataDir,
            prootPath = prootPath,
            sharedDir = sharedDir,
            bundledImage = ::bundledImage,
            density = density,
            powerManager = powerManager,
            scope = scope,
            getTextSize = { _textSize.value },
            saveTextSize = { setTextSize(it) },
        )
        _sessions.value = _sessions.value + controller
        _activeId.value = controller.id
        return controller
    }

    fun select(id: String) {
        _activeId.value = id
    }

    fun closeSession(id: String) {
        val list = _sessions.value.toMutableList()
        val idx = list.indexOfFirst { it.id == id }
        if (idx >= 0) {
            list.removeAt(idx).close()
            _sessions.value = list
            if (_activeId.value == id) _activeId.value = list.lastOrNull()?.id
        }
    }

    fun closeAll() {
        _sessions.value.forEach { it.close() }
        _sessions.value = emptyList()
        _activeId.value = null
    }

    fun setBackground(bg: Boolean) {
        _sessions.value.forEach { it.setBackground(bg) }
    }

    fun setKeepScreenAwake(enabled: Boolean) {
        _keepScreenAwake.value = enabled
        prefs.edit().putBoolean("keepScreenAwake", enabled).apply()
    }

    fun setTextSize(pt: Int) {
        val clamped = pt.coerceIn(10, 32)
        _textSize.value = clamped
        prefs.edit().putInt("textSize", clamped).apply()
    }

    fun refreshRootfs() {
        _rootfs.value = rootfsInfo(dataDir)
    }

    fun updateDefaultShell(shell: String) {
        runCatching { setDefaultShell(dataDir, shell) }
        _rootfs.value = rootfsInfo(dataDir)
    }

    fun downloadRootfs(customUrl: String?) {
        if (_downloading.value) return
        _downloading.value = true
        _downloadError.value = null
        _downloadProgress.value = 0f
        _downloadStage.value = "Starting download…"
        val url = customUrl?.trim()?.takeIf { it.isNotEmpty() }
        scope.launch(Dispatchers.IO) {
            try {
                downloadImage(
                    dataDir = dataDir,
                    customUrl = url,
                    callback = object : ProgressCallback {
                        override fun onProgress(downloaded: ULong, total: ULong, stage: String) {
                            _downloadStage.value = stage
                            if (total > 0uL) {
                                _downloadProgress.value = (downloaded.toDouble() / total.toDouble()).toFloat().coerceIn(0f, 1f)
                            }
                        }
                    },
                )
                _downloadProgress.value = 1f
                _downloadStage.value = "Alpine installed"
                _rootfs.value = rootfsInfo(dataDir)
            } catch (e: Exception) {
                _downloadError.value = e.message ?: "Download failed"
            } finally {
                _downloading.value = false
            }
        }
    }

    fun resetRootfs() {
        scope.launch(Dispatchers.IO) {
            runCatching { deleteImage(dataDir) }
            _rootfs.value = rootfsInfo(dataDir)
        }
    }
}
