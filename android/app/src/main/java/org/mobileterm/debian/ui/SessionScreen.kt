package org.mobileterm.debian.ui

import android.content.ClipData
import android.content.ClipDescription
import android.content.ClipboardManager
import android.content.Context
import android.os.PersistableBundle
import androidx.compose.foundation.Canvas
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.gestures.awaitEachGesture
import androidx.compose.foundation.gestures.awaitFirstDown
import androidx.compose.foundation.gestures.calculateCentroid
import androidx.compose.foundation.gestures.calculatePan
import androidx.compose.foundation.gestures.calculateZoom
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.ime
import androidx.compose.foundation.layout.offset
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.safeDrawingPadding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.BasicTextField
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.material3.Button
import androidx.compose.material3.Card
import androidx.compose.material3.DropdownMenu
import androidx.compose.material3.DropdownMenuItem
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.alpha
import androidx.compose.ui.draw.clip
import androidx.compose.ui.draw.clipToBounds
import androidx.compose.ui.focus.FocusRequester
import androidx.compose.ui.focus.focusRequester
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.drawscope.scale
import androidx.compose.ui.input.key.KeyEventType
import androidx.compose.ui.input.key.key
import androidx.compose.ui.input.key.nativeKeyCode
import androidx.compose.ui.input.key.onPreviewKeyEvent
import androidx.compose.ui.input.key.type
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.layout.onSizeChanged
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.platform.LocalSoftwareKeyboardController
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.text.TextRange
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.text.input.TextFieldValue
import androidx.compose.ui.unit.IntOffset
import androidx.compose.ui.unit.IntSize
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import kotlin.math.abs
import kotlin.math.min
import kotlin.math.roundToInt
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import org.mobileterm.debian.data.ShellSessionController
import org.mobileterm.debian.data.ShellState

private const val ESCAPE = 0xff1bu
private const val TAB = 0xff09u
private const val CONTROL = 0xffe3u
private const val ALT = 0xffe9u
private const val DELETE = 0xffffu
private const val SHIFT = 0xffe1u
private const val LONG_PRESS_MS = 550L

private val HardwareKeys = mapOf(
    android.view.KeyEvent.KEYCODE_ENTER to 0xff0du,
    android.view.KeyEvent.KEYCODE_DEL to 0xff08u,
    android.view.KeyEvent.KEYCODE_FORWARD_DEL to DELETE,
    android.view.KeyEvent.KEYCODE_TAB to TAB,
    android.view.KeyEvent.KEYCODE_ESCAPE to ESCAPE,
    android.view.KeyEvent.KEYCODE_DPAD_LEFT to 0xff51u,
    android.view.KeyEvent.KEYCODE_DPAD_UP to 0xff52u,
    android.view.KeyEvent.KEYCODE_DPAD_RIGHT to 0xff53u,
    android.view.KeyEvent.KEYCODE_DPAD_DOWN to 0xff54u,
    android.view.KeyEvent.KEYCODE_MOVE_HOME to 0xff50u,
    android.view.KeyEvent.KEYCODE_MOVE_END to 0xff57u,
    android.view.KeyEvent.KEYCODE_PAGE_UP to 0xff55u,
    android.view.KeyEvent.KEYCODE_PAGE_DOWN to 0xff56u,
    android.view.KeyEvent.KEYCODE_CTRL_LEFT to CONTROL,
    android.view.KeyEvent.KEYCODE_CTRL_RIGHT to 0xffe4u,
    android.view.KeyEvent.KEYCODE_ALT_LEFT to ALT,
    android.view.KeyEvent.KEYCODE_INSERT to 0xff63u,
    android.view.KeyEvent.KEYCODE_NUMPAD_ENTER to 0xff0du,
    android.view.KeyEvent.KEYCODE_SHIFT_LEFT to SHIFT,
    android.view.KeyEvent.KEYCODE_SHIFT_RIGHT to 0xffe2u,
) + (0..11).associate { android.view.KeyEvent.KEYCODE_F1 + it to 0xffbeu + it.toUInt() }

@Composable
fun SessionScreen(
    controller: ShellSessionController,
    onClose: () -> Unit,
    onSidebar: () -> Unit,
) {
    val state by controller.state.collectAsState()
    val keyboard = LocalSoftwareKeyboardController.current
    val focus = remember { FocusRequester() }
    val ime = WindowInsets.ime
    val density = LocalDensity.current

    fun showKeyboard() {
        focus.requestFocus()
        keyboard?.show()
    }
    fun toggleKeyboard() {
        if (ime.getBottom(density) > 0) keyboard?.hide() else showKeyboard()
    }

    Column(Modifier.fillMaxSize().background(Color.Black).safeDrawingPadding()) {
        Box(Modifier.weight(1f).fillMaxWidth(), contentAlignment = Alignment.Center) {
            Box(Modifier.padding(horizontal = 10.dp)) {
                TerminalCanvas(controller, ::showKeyboard)
            }
            when (val current = state) {
                is ShellState.Running -> {}
                ShellState.Starting -> Text("Starting Debian Trixie…")
                is ShellState.Closed -> Card(Modifier.padding(16.dp)) {
                    Column(Modifier.padding(16.dp), verticalArrangement = Arrangement.spacedBy(10.dp)) {
                        Text("The shell has exited", style = MaterialTheme.typography.titleLarge)
                        current.error?.let { Text(it) }
                        Button(onClick = controller::start) { Text("Restart shell") }
                        TextButton(onClick = onClose) { Text("Close") }
                    }
                }
            }
        }
        Controls(
            controller = controller,
            backend = (state as? ShellState.Running)?.backend,
            focus = focus,
            toggleKeyboard = ::toggleKeyboard,
            onClose = onClose,
            onSidebar = onSidebar,
        )
    }
}

@Composable
private fun TerminalCanvas(controller: ShellSessionController, onTap: () -> Unit) {
    val frame by controller.frame.collectAsState()
    var menu by remember { mutableStateOf<Offset?>(null) }
    val scope = rememberCoroutineScope()
    val context = LocalContext.current
    val clipboard = remember { context.getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager }

    fun fit(width: Float, height: Float): Float {
        val bitmap = controller.bitmap ?: return 1f
        return min(width / bitmap.width, height / bitmap.height)
    }

    fun send(at: Offset, buttons: UInt, width: Float, height: Float) {
        val bitmap = controller.bitmap ?: return
        val factor = fit(width, height)
        val x = (at.x / factor).toInt().coerceIn(0, bitmap.width - 1)
        val y = (at.y / factor).toInt().coerceIn(0, bitmap.height - 1)
        controller.session?.sendMouse(x.toUInt(), y.toUInt(), buttons)
    }

    var area by remember { mutableStateOf(IntSize.Zero) }
    fun click(at: Offset, button: UInt) {
        for (b in listOf(0u, button, 0u)) send(at, b, area.width.toFloat(), area.height.toFloat())
    }

    Box(Modifier.fillMaxSize()) {
        Canvas(
            Modifier.fillMaxSize().clipToBounds().onSizeChanged {
                area = it
                controller.resize(it.width, it.height)
            }.pointerInput(controller) {
                awaitEachGesture {
                    val width = size.width.toFloat()
                    val height = size.height.toFloat()
                    val down = awaitFirstDown()
                    val start = down.position
                    var last = start
                    var dragging = false
                    var fingers = 1
                    val ended = withTimeoutOrNull(LONG_PRESS_MS) {
                        var tapped: Boolean? = null
                        while (tapped == null) {
                            val event = awaitPointerEvent()
                            val change = event.changes.first()
                            if (event.changes.none { it.pressed }) {
                                tapped = true
                            } else {
                                fingers = event.changes.count { it.pressed }
                                dragging = (change.position - start).getDistance() > viewConfiguration.touchSlop
                                last = change.position
                                if (fingers > 1 || dragging) tapped = false
                            }
                        }
                        tapped
                    }
                    if (ended == true) {
                        click(start, 1u)
                        onTap()
                        return@awaitEachGesture
                    }
                    if (ended == null) {
                        // Long-press + drag selects text (Shift held for tmux/vim compatibility).
                        var end = start
                        controller.session?.sendKey(SHIFT, true)
                        try {
                            send(start, 0u, width, height)
                            send(start, 1u, width, height)
                            do {
                                val event = awaitPointerEvent()
                                event.changes.forEach { it.consume() }
                                event.changes.firstOrNull { it.pressed }?.let {
                                    end = it.position
                                    send(end, 1u, width, height)
                                }
                            } while (event.changes.any { it.pressed })
                        } finally {
                            send(end, 0u, width, height)
                            controller.session?.sendKey(SHIFT, false)
                        }
                        val selected = (end - start).getDistance() > viewConfiguration.touchSlop
                        scope.launch {
                            if (selected) delay(200)
                            menu = end
                        }
                        return@awaitEachGesture
                    }
                    val two = fingers > 1
                    if (!two) {
                        send(start, 0u, width, height)
                        send(start, 1u, width, height)
                    }
                    var twoStarted = two
                    var scrolled = 0f
                    var pinched = 1f
                    val startSize = controller.getTextSize()
                    while (true) {
                        val event = awaitPointerEvent()
                        event.changes.forEach { it.consume() }
                        val pressed = event.changes.count { it.pressed }
                        if (pressed == 0) break
                        if (pressed > 1) {
                            if (!twoStarted && dragging) send(last, 0u, width, height)
                            twoStarted = true
                            val zoomChange = event.calculateZoom()
                            val pan = event.calculatePan()
                            val centre = event.calculateCentroid()
                            if (centre == Offset.Unspecified) continue
                            pinched *= zoomChange
                            if (abs(pinched - 1f) > 0.08f) {
                                val next = (startSize * pinched).roundToInt().coerceIn(10, 32)
                                if (next != controller.getTextSize()) controller.setTextSize(next)
                            } else {
                                scrolled += pan.y
                                while (abs(scrolled) > 40) {
                                    val scrollDown = scrolled < 0
                                    scrolled += if (scrollDown) 40 else -40
                                    click(centre, if (scrollDown) 16u else 8u)
                                }
                            }
                        } else if (!twoStarted) {
                            val next = event.changes.first { it.pressed }.position
                            send(next, 1u, width, height)
                            last = next
                        }
                    }
                    if (!twoStarted) {
                        send(last, 0u, width, height)
                        val end = last
                        scope.launch {
                            delay(200)
                            menu = end
                        }
                    }
                }
            },
        ) {
            frame
            synchronized(controller.lock) {
                val image = controller.imageBitmap ?: return@Canvas
                scale(fit(size.width, size.height), pivot = Offset.Zero) { drawImage(image) }
            }
        }

        menu?.let { at ->
            Box(Modifier.offset { IntOffset(at.x.toInt(), at.y.toInt()) }) {
                DropdownMenu(expanded = true, onDismissRequest = { menu = null }) {
                    controller.remoteText?.let { text ->
                        DropdownMenuItem(
                            text = { Text("Copy ${preview(text)}") },
                            onClick = { copySensitive(clipboard, text); menu = null },
                        )
                    }
                    if (clipboard.hasPrimaryClip()) {
                        DropdownMenuItem(
                            text = { Text("Paste") },
                            onClick = { paste(context, clipboard, controller); menu = null },
                        )
                    }
                }
            }
        }
    }
}

private fun preview(text: String): String {
    val start = text.take(40).split(Regex("\\s+")).filter { it.isNotEmpty() }.joinToString(" ")
    return "“$start${if (text.length > 40) "…" else ""}”"
}

private fun copySensitive(clipboard: ClipboardManager, text: String) {
    val clip = ClipData.newPlainText("Terminal text", text)
    clip.description.extras = PersistableBundle().apply { putBoolean(ClipDescription.EXTRA_IS_SENSITIVE, true) }
    clipboard.setPrimaryClip(clip)
}

private fun paste(context: Context, clipboard: ClipboardManager, controller: ShellSessionController) {
    val text = clipboard.primaryClip?.getItemAt(0)?.coerceToText(context)?.toString().orEmpty()
    if (text.isNotEmpty()) controller.session?.sendClipboard(text)
}

@Composable
private fun Controls(
    controller: ShellSessionController,
    backend: String?,
    focus: FocusRequester,
    toggleKeyboard: () -> Unit,
    onClose: () -> Unit,
    onSidebar: () -> Unit,
) {
    val context = LocalContext.current
    val clipboard = remember { context.getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager }
    val remoteText by controller.clipboard.collectAsState()
    var control by remember { mutableStateOf(false) }
    var alt by remember { mutableStateOf(false) }
    var moreKeys by remember { mutableStateOf(false) }

    fun press(keysym: UInt) {
        controller.session?.sendShortcut(listOfNotNull(CONTROL.takeIf { control }, ALT.takeIf { alt }, keysym))
        control = false
        alt = false
    }

    Row(
        Modifier.fillMaxWidth().horizontalScroll(rememberScrollState()).padding(horizontal = 6.dp, vertical = 3.dp),
        horizontalArrangement = Arrangement.spacedBy(5.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        KeyboardInput(controller, focus, control, alt) {
            control = false
            alt = false
        }
        BarKey("☰", onClick = onSidebar)
        if (backend != null) Text(backend, color = MaterialTheme.colorScheme.secondary, fontSize = 12.sp)
        BarKey("Keyboard", strong = true, onClick = toggleKeyboard)
        remoteText?.let { text ->
            BarKey("Copy", strong = true, onClick = {
                copySensitive(clipboard, text)
                controller.clipboardTaken()
            })
            Text(preview(text), style = MaterialTheme.typography.bodySmall, maxLines = 1)
        }
        BarKey("Paste", onClick = { paste(context, clipboard, controller) })
        BarKey(if (control) "Ctrl ✓" else "Ctrl", onClick = { control = !control })
        BarKey(if (alt) "Alt ✓" else "Alt", onClick = { alt = !alt })
        BarKey("Esc", onClick = { press(ESCAPE) })
        BarKey("Tab", onClick = { press(TAB) })
        for ((label, keysym) in listOf("←" to 0xff51u, "↑" to 0xff52u, "↓" to 0xff54u, "→" to 0xff53u)) {
            BarKey(label, onClick = { press(keysym) })
        }
        Box {
            BarKey("Fn", onClick = { moreKeys = true })
            DropdownMenu(expanded = moreKeys, onDismissRequest = { moreKeys = false }) {
                val keys = (1..12).map { "F$it" to 0xffbdu + it.toUInt() } + listOf(
                    "Home" to 0xff50u, "End" to 0xff57u, "PgUp" to 0xff55u, "PgDn" to 0xff56u, "Ins" to 0xff63u, "Del" to DELETE,
                )
                for (row in keys.chunked(4)) {
                    Row {
                        for ((label, keysym) in row) {
                            TextButton(onClick = { press(keysym); moreKeys = false }) { Text(label) }
                        }
                    }
                }
            }
        }
        for ((label, command) in listOf("tmux: new" to "c", "split |" to "%", "split —" to "\"", "next" to "n", "zoom" to "z", "detach" to "d")) {
            BarKey(label, onClick = { controller.session?.sendTmux(command) })
        }
        BarKey("Close", onClick = onClose)
    }
}

@Composable
private fun BarKey(label: String, strong: Boolean = false, onClick: () -> Unit) {
    val colors = MaterialTheme.colorScheme
    Box(
        Modifier.height(30.dp).widthIn(min = 34.dp).clip(RoundedCornerShape(8.dp))
            .background(if (strong) colors.primary else colors.secondaryContainer)
            .clickable(role = Role.Button, onClick = onClick).padding(horizontal = 9.dp),
        contentAlignment = Alignment.Center,
    ) {
        Text(label, fontSize = 12.sp, maxLines = 1, color = if (strong) colors.onPrimary else colors.onSecondaryContainer)
    }
}

@Composable
private fun KeyboardInput(
    controller: ShellSessionController,
    focus: FocusRequester,
    control: Boolean,
    alt: Boolean,
    onModifiersUsed: () -> Unit,
) {
    val empty = remember { TextFieldValue("\u200b", TextRange(1)) }
    var value by remember { mutableStateOf(empty) }
    val held = remember { mutableMapOf<Int, UInt>() }
    BasicTextField(
        value = value,
        onValueChange = { next ->
            val session = controller.session
            if (next.composition != null) {
                value = next
            } else {
                val text = next.text.replace("\u200b", "")
                if (text.isEmpty() && next.text.isEmpty()) {
                    session?.sendShortcut(listOf(0xff08u))
                } else if ((control || alt) && text.isNotEmpty()) {
                    val first = if (control) text.first().lowercaseChar() else text.first()
                    val keysym = if (first == '\n') 0xff0du else first.code.toUInt()
                    session?.sendShortcut(listOfNotNull(CONTROL.takeIf { control }, ALT.takeIf { alt }, keysym))
                    onModifiersUsed()
                } else {
                    session?.typeText(text)
                }
                value = empty
            }
        },
        keyboardOptions = KeyboardOptions(autoCorrectEnabled = false, keyboardType = KeyboardType.Password),
        modifier = Modifier.size(1.dp).alpha(0f).focusRequester(focus).onPreviewKeyEvent { event ->
            val code = event.key.nativeKeyCode
            when (event.type) {
                KeyEventType.KeyDown -> {
                    val keysym = HardwareKeys[code]
                        ?: character(event.nativeKeyEvent).takeIf { it in 0x20..0x7e || it in 0xa0..0xff }?.toUInt()
                        ?: return@onPreviewKeyEvent false
                    held[code] = keysym
                    controller.session?.sendKey(keysym, true)
                    true
                }
                KeyEventType.KeyUp -> held.remove(code)?.let { controller.session?.sendKey(it, false) } != null
                else -> false
            }
        },
    )
}

private fun character(event: android.view.KeyEvent): Int {
    var unused = android.view.KeyEvent.META_CTRL_MASK or android.view.KeyEvent.META_META_MASK
    if (event.metaState and android.view.KeyEvent.META_ALT_RIGHT_ON == 0) unused = unused or android.view.KeyEvent.META_ALT_MASK
    return event.getUnicodeChar(event.metaState and unused.inv())
}
