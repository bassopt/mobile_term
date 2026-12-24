package org.mobileterm.debian.ui

import androidx.activity.compose.BackHandler
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxHeight
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.safeDrawingPadding
import androidx.compose.foundation.layout.statusBarsPadding
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.Button
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.key
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalConfiguration
import androidx.compose.ui.unit.dp
import org.mobileterm.debian.data.SessionStore
import org.mobileterm.debian.data.ShellState

private val SidebarBg = Color(0xFF0E1117)
private val SidebarRowBg = Color(0xFF181C24)

/**
 * Adaptive layout matching GuacaRust:
 * - Unfolded foldables & tablets (>= 700.dp): collapsible side-by-side sidebar + terminal detail
 * - Phones / folded outer screen (< 700.dp): single-pane with back-gesture navigation
 */
@Composable
fun App(store: SessionStore, onKeepScreenAwake: (Boolean) -> Unit) = Surface(Modifier.fillMaxSize()) {
    val sessions by store.sessions.collectAsState()
    val activeId by store.activeId.collectAsState()
    val keepAwake by store.keepScreenAwake.collectAsState()
    val active = sessions.firstOrNull { it.id == activeId }

    LaunchedEffect(keepAwake, active) {
        onKeepScreenAwake(keepAwake && active != null)
    }

    var settings by rememberSaveable { mutableStateOf(false) }
    var showList by rememberSaveable { mutableStateOf(false) }
    // The shell list on a phone keeps its own colour behind the system bars too.
    val listOnly = LocalConfiguration.current.screenWidthDp < 700 && !settings && (active == null || showList)

    // Screen edges and the keyboard are handled here, on a node that outlives
    // layout changes: screens rebuilt by a rotation kept the old insets. The
    // padding helpers further down see these insets as already consumed.
    BoxWithConstraints(Modifier.fillMaxSize().background(if (listOnly) SidebarBg else Color.Black).safeDrawingPadding()) {
        val wide = maxWidth >= 700.dp
        var hidden by rememberSaveable { mutableStateOf(true) }

        @Composable
        fun Sidebar(modifier: Modifier) = Column(modifier.background(SidebarBg).statusBarsPadding()) {
            Row(
                Modifier.fillMaxWidth().padding(horizontal = 16.dp, vertical = 12.dp),
                horizontalArrangement = Arrangement.SpaceBetween,
                verticalAlignment = Alignment.CenterVertically,
            ) {
                Text("Shells", style = MaterialTheme.typography.titleLarge)
                TextButton(onClick = {
                    store.newSession()
                    settings = false
                    showList = false
                }) { Text("+ New") }
            }
            LazyColumn(
                Modifier.weight(1f).fillMaxWidth().padding(horizontal = 10.dp),
                verticalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                items(sessions, key = { it.id }) { session ->
                    val selected = !settings && session.id == activeId
                    val st by session.state.collectAsState()
                    val subtitle = when (val cur = st) {
                        is ShellState.Running -> cur.backend
                        ShellState.Starting -> "Starting…"
                        is ShellState.Closed -> "Exited"
                    }
                    Row(
                        Modifier.fillMaxWidth()
                            .clip(RoundedCornerShape(10.dp))
                            .background(if (selected) MaterialTheme.colorScheme.primaryContainer else SidebarRowBg)
                            .clickable {
                                store.select(session.id)
                                settings = false
                                showList = false
                            }
                            .padding(horizontal = 14.dp, vertical = 12.dp),
                        horizontalArrangement = Arrangement.SpaceBetween,
                        verticalAlignment = Alignment.CenterVertically,
                    ) {
                        Column(Modifier.weight(1f)) {
                            Text(session.title, color = Color.White)
                            Text(subtitle, style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.secondary)
                        }
                        TextButton(onClick = { store.closeSession(session.id) }) { Text("✕") }
                    }
                }
            }
            Row(
                Modifier.fillMaxWidth()
                    .background(if (settings) MaterialTheme.colorScheme.primaryContainer else SidebarBg)
                    .clickable {
                        settings = true
                        showList = false
                    }
                    .navigationBarsPadding()
                    .padding(18.dp),
                verticalAlignment = Alignment.CenterVertically,
            ) {
                Text("⚙  Settings")
            }
        }

        @Composable
        fun Detail(modifier: Modifier) = Box(modifier, contentAlignment = Alignment.Center) {
            if (settings) {
                SettingsScreen(store, onBack = { settings = false })
            } else if (active != null) {
                key(active.id) {
                    SessionScreen(
                        controller = active,
                        onClose = { store.closeSession(active.id) },
                        onSidebar = { if (wide) hidden = !hidden else showList = true },
                    )
                }
            } else {
                Column(horizontalAlignment = Alignment.CenterHorizontally, verticalArrangement = Arrangement.spacedBy(12.dp)) {
                    Text("No shell open")
                    Button(onClick = { store.newSession() }) { Text("New Alpine Shell") }
                }
            }
        }

        BackHandler(enabled = settings || (!wide && active != null && !showList)) {
            if (settings) settings = false else showList = true
        }

        if (wide) {
            Row(Modifier.fillMaxSize()) {
                if (!hidden || (active == null && !settings)) {
                    Sidebar(Modifier.width(300.dp).fillMaxHeight())
                }
                Detail(Modifier.weight(1f).fillMaxHeight())
            }
        } else if (settings || (active != null && !showList)) {
            Detail(Modifier.fillMaxSize())
        } else {
            Sidebar(Modifier.fillMaxSize())
        }
    }
}
