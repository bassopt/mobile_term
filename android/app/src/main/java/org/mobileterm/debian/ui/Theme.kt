package org.mobileterm.debian.ui

import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.darkColorScheme
import androidx.compose.runtime.Composable
import androidx.compose.ui.graphics.Color

/** Pure OLED black palette matching GuacaRust with emerald accent for Debian Trixie status. */
private val Colors = darkColorScheme(
    primary = Color(0xFF60A5FA),
    onPrimary = Color(0xFF0A1A3A),
    primaryContainer = Color(0xFF172554),
    onPrimaryContainer = Color(0xFFDBEAFE),
    secondary = Color(0xFF4ADE80),
    onSecondary = Color(0xFF052E16),
    secondaryContainer = Color(0xFF181B23),
    onSecondaryContainer = Color(0xFFF4F5F7),
    background = Color.Black,
    onBackground = Color(0xFFF4F5F7),
    surface = Color.Black,
    onSurface = Color(0xFFF4F5F7),
    surfaceContainerLowest = Color(0xFF050507),
    surfaceContainerLow = Color(0xFF0B0C10),
    surfaceContainer = Color(0xFF111319),
    surfaceContainerHigh = Color(0xFF181B23),
    surfaceContainerHighest = Color(0xFF1F232E),
)

@Composable
fun MobileTermTheme(content: @Composable () -> Unit) = MaterialTheme(colorScheme = Colors, content = content)
