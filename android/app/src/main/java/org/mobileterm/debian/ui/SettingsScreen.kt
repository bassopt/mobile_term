package org.mobileterm.debian.ui

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.safeDrawingPadding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.DropdownMenu
import androidx.compose.material3.DropdownMenuItem
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Slider
import androidx.compose.material3.Switch
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.unit.dp
import kotlin.math.roundToInt
import org.mobileterm.debian.data.SessionStore

@Composable
fun SettingsScreen(store: SessionStore, onBack: () -> Unit) {
    val rootfs by store.rootfs.collectAsState()
    val downloading by store.downloading.collectAsState()
    val progress by store.downloadProgress.collectAsState()
    val stage by store.downloadStage.collectAsState()
    val error by store.downloadError.collectAsState()
    val keepAwake by store.keepScreenAwake.collectAsState()
    val textSize by store.textSize.collectAsState()
    var customUrl by remember { mutableStateOf("") }

    LaunchedEffect(Unit) { store.refreshRootfs() }

    Column(
        Modifier.fillMaxSize().safeDrawingPadding().verticalScroll(rememberScrollState()).padding(20.dp),
        verticalArrangement = Arrangement.spacedBy(14.dp),
    ) {
        Row(Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.SpaceBetween, verticalAlignment = Alignment.CenterVertically) {
            Text("Settings", style = MaterialTheme.typography.headlineMedium)
            TextButton(onClick = onBack) { Text("Done") }
        }

        Text("Alpine Linux", style = MaterialTheme.typography.titleMedium, color = MaterialTheme.colorScheme.secondary)
        Text("OS: ${rootfs.osRelease}")
        Text("Architecture: ${rootfs.arch}")
        Text("Binaries: ${if (rootfs.hasNativeBinaries) "Installed" else "Skeleton only"}")
        Text(String.format("Disk usage: %.1f MB", rootfs.diskMb))

        OutlinedTextField(
            value = customUrl,
            onValueChange = { customUrl = it },
            label = { Text("Custom rootfs tarball URL (optional, https)") },
            singleLine = true,
            modifier = Modifier.fillMaxWidth(),
        )

        if (downloading) {
            LinearProgressIndicator(progress = { progress }, modifier = Modifier.fillMaxWidth())
            stage?.let { Text(it, style = MaterialTheme.typography.bodySmall) }
        } else {
            Button(onClick = { store.downloadRootfs(customUrl) }) {
                Text("Download plain Alpine (no extra tools)")
            }
        }
        error?.let { Text(it, color = MaterialTheme.colorScheme.error) }
        var confirmReset by remember { mutableStateOf(false) }
        OutlinedButton(enabled = !downloading, onClick = { confirmReset = true }) {
            Text("Reset rootfs")
        }
        if (confirmReset) {
            AlertDialog(
                onDismissRequest = { confirmReset = false },
                title = { Text("Reset rootfs?") },
                text = { Text("This permanently deletes Alpine, installed packages and your files, including /root and /home.") },
                confirmButton = {
                    TextButton(onClick = {
                        confirmReset = false
                        store.resetRootfs()
                    }) { Text("Delete everything", color = MaterialTheme.colorScheme.error) }
                },
                dismissButton = { TextButton(onClick = { confirmReset = false }) { Text("Cancel") } },
            )
        }

        HorizontalDivider()
        Text("Terminal & Battery", style = MaterialTheme.typography.titleMedium, color = MaterialTheme.colorScheme.primary)
        var shellMenuOpen by remember { mutableStateOf(false) }
        Row(
            Modifier.fillMaxWidth(),
            horizontalArrangement = Arrangement.SpaceBetween,
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Column(Modifier.weight(1f)) {
                Text("Default shell")
                Text(
                    "Applies to new shells (or run chsh -s <shell>)",
                    style = MaterialTheme.typography.bodySmall,
                )
            }
            Box {
                OutlinedButton(onClick = { shellMenuOpen = true }) {
                    Text(rootfs.defaultShell)
                }
                DropdownMenu(expanded = shellMenuOpen, onDismissRequest = { shellMenuOpen = false }) {
                    for (shell in rootfs.availableShells) {
                        DropdownMenuItem(
                            text = { Text(shell) },
                            onClick = {
                                store.updateDefaultShell(shell)
                                shellMenuOpen = false
                            },
                        )
                    }
                }
            }
        }
        Text("Text size: $textSize pt")
        Slider(
            value = textSize.toFloat(),
            onValueChange = { store.setTextSize(it.roundToInt()) },
            valueRange = 10f..32f,
        )
        Row(
            Modifier.fillMaxWidth(),
            horizontalArrangement = Arrangement.SpaceBetween,
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Column(Modifier.weight(1f)) {
                Text("Keep screen awake while running")
                Text(
                    "Off by default to save battery. Automatically disabled in Android Battery Saver, which also caps rendering to 15 FPS.",
                    style = MaterialTheme.typography.bodySmall,
                )
            }
            Switch(checked = keepAwake, onCheckedChange = store::setKeepScreenAwake)
        }
    }
}
