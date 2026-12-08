package io.gitlab.hongtao1207.nudge.app

import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.ime
import androidx.compose.foundation.layout.navigationBars
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.statusBars
import androidx.compose.foundation.layout.union
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.layout.windowInsetsPadding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.lazy.rememberLazyListState
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.Button
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.DropdownMenu
import androidx.compose.material3.DropdownMenuItem
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.platform.LocalClipboardManager
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.AnnotatedString
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontStyle
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import com.google.mlkit.vision.barcode.common.Barcode
import com.google.mlkit.vision.codescanner.GmsBarcodeScannerOptions
import com.google.mlkit.vision.codescanner.GmsBarcodeScanning
import io.gitlab.hongtao1207.nudge.protocol.ControllerEvent
import io.gitlab.hongtao1207.nudge.protocol.ModelInfo

@Composable
fun ChatScreen(viewModel: ChatViewModel) {
    val state by viewModel.state.collectAsState()
    val listState = rememberLazyListState()

    androidx.compose.runtime.LaunchedEffect(state.lines.size) {
        if (state.lines.isNotEmpty()) listState.animateScrollToItem(state.lines.lastIndex)
    }

    // Only the top bar here; the bottom inset is applied once on the input bar, since
    // chaining systemBarsPadding()+imePadding() double-counts the nav-bar region.
    Column(
        modifier = Modifier
            .fillMaxSize()
            .windowInsetsPadding(WindowInsets.statusBars),
    ) {
        StatusBar(
            state = state,
            onDetach = viewModel::detach,
            onDisconnect = viewModel::disconnect,
            onReattach = viewModel::reattach,
        )

        state.sessionInfo?.let {
            ContextBar(it, state.capabilities, state.contextTokens, state.contextWindow, viewModel::selectModel)
        }

        // A detached session is still bound and reattaches via the status bar, not here.
        if (state.connection == Connection.Disconnected || state.connection == Connection.Error) {
            PairingRow(onConnect = viewModel::connect)
        }

        LazyColumn(
            state = listState,
            modifier = Modifier
                .weight(1f)
                .fillMaxWidth()
                .padding(horizontal = 8.dp),
            verticalArrangement = Arrangement.spacedBy(6.dp),
        ) {
            items(state.lines, key = { it.id }) { line -> ChatRow(line) }
        }

        state.pendingPermission?.let { pending ->
            PermissionPrompt(
                pending = pending,
                onAllow = { viewModel.respondPermission(true) },
                onDeny = { viewModel.respondPermission(false) },
            )
        }

        if (state.turnInFlight) {
            LinearProgressIndicator(modifier = Modifier.fillMaxWidth())
        }

        MessageInput(
            enabled = state.connection == Connection.Attached,
            onSend = viewModel::send,
        )
    }
}

@Composable
private fun StatusBar(
    state: ChatUiState,
    onDetach: () -> Unit,
    onDisconnect: () -> Unit,
    onReattach: () -> Unit,
) {
    val color = when (state.connection) {
        Connection.Attached -> MaterialTheme.colorScheme.primaryContainer
        Connection.Connecting -> MaterialTheme.colorScheme.secondaryContainer
        Connection.Busy -> MaterialTheme.colorScheme.tertiaryContainer
        Connection.Error -> MaterialTheme.colorScheme.errorContainer
        Connection.Detached, Connection.Disconnected -> MaterialTheme.colorScheme.surfaceVariant
    }
    Surface(color = color, modifier = Modifier.fillMaxWidth()) {
        Row(
            modifier = Modifier.padding(horizontal = 12.dp, vertical = 4.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            StatusIndicator(state.connection)
            Spacer(Modifier.width(8.dp))
            Text(
                text = state.status,
                style = MaterialTheme.typography.labelLarge,
                modifier = Modifier.weight(1f),
            )
            when (state.connection) {
                Connection.Attached, Connection.Connecting -> {
                    TextButton(onClick = onDetach) { Text("Detach") }
                    TextButton(onClick = onDisconnect) { Text("Disconnect") }
                }
                Connection.Detached, Connection.Busy -> {
                    TextButton(onClick = onReattach) { Text("Reattach") }
                    TextButton(onClick = onDisconnect) { Text("Disconnect") }
                }
                Connection.Disconnected, Connection.Error -> {}
            }
        }
    }
}

@Composable
private fun StatusIndicator(connection: Connection) {
    if (connection == Connection.Connecting) {
        CircularProgressIndicator(modifier = Modifier.size(14.dp), strokeWidth = 2.dp)
        return
    }
    val dot = when (connection) {
        Connection.Attached -> MaterialTheme.colorScheme.primary
        Connection.Busy -> MaterialTheme.colorScheme.tertiary
        Connection.Error -> MaterialTheme.colorScheme.error
        else -> MaterialTheme.colorScheme.outline
    }
    Box(modifier = Modifier.size(10.dp).clip(CircleShape).background(dot))
}

// The session label is the name once renamed, else the uuid; both work with `--resume`.
@Composable
private fun ContextBar(
    info: SessionContext,
    capabilities: ControllerEvent.Capabilities?,
    contextTokens: Long,
    contextWindow: Long?,
    onSelectModel: (String) -> Unit,
) {
    var expanded by rememberSaveable { mutableStateOf(false) }
    val clipboard = LocalClipboardManager.current
    val sessionLabel = info.sessionName ?: info.sessionId
    Surface(color = MaterialTheme.colorScheme.surfaceVariant, modifier = Modifier.fillMaxWidth()) {
        Column(modifier = Modifier.padding(horizontal = 12.dp, vertical = 4.dp)) {
            Row(
                modifier = Modifier.fillMaxWidth(),
                verticalAlignment = Alignment.CenterVertically,
            ) {
                if (info.auto) {
                    Surface(
                        color = MaterialTheme.colorScheme.tertiary,
                        shape = RoundedCornerShape(4.dp),
                    ) {
                        Text(
                            text = "AUTO",
                            style = MaterialTheme.typography.labelSmall,
                            color = MaterialTheme.colorScheme.onTertiary,
                            modifier = Modifier.padding(horizontal = 6.dp, vertical = 1.dp),
                        )
                    }
                    Spacer(modifier = Modifier.width(6.dp))
                }
                if (info.yolo) {
                    Surface(
                        color = MaterialTheme.colorScheme.error,
                        shape = RoundedCornerShape(4.dp),
                    ) {
                        Text(
                            text = "YOLO",
                            style = MaterialTheme.typography.labelSmall,
                            color = MaterialTheme.colorScheme.onError,
                            modifier = Modifier.padding(horizontal = 6.dp, vertical = 1.dp),
                        )
                    }
                    Spacer(modifier = Modifier.width(6.dp))
                }
                ModelPicker(
                    current = info.model,
                    models = capabilities?.models.orEmpty(),
                    onSelect = onSelectModel,
                    modifier = Modifier.weight(1f),
                )
                info.gitBranch?.let {
                    Text(
                        text = " · $it",
                        style = MaterialTheme.typography.labelMedium,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                    )
                }
                Text(
                    text = if (expanded) "  ⌃" else "  ⌄",
                    style = MaterialTheme.typography.labelMedium,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                    modifier = Modifier.clickable { expanded = !expanded },
                )
            }
            ContextLine(contextUsage(contextTokens, contextWindow))
            if (expanded) {
                Text(
                    text = info.cwd,
                    style = MaterialTheme.typography.bodySmall.copy(fontFamily = FontFamily.Monospace),
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                    modifier = Modifier.padding(top = 2.dp),
                )
                Row(verticalAlignment = Alignment.CenterVertically) {
                    Text(
                        text = sessionLabel,
                        style = MaterialTheme.typography.bodySmall.copy(fontFamily = FontFamily.Monospace),
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                        modifier = Modifier.weight(1f),
                    )
                    TextButton(
                        onClick = { clipboard.setText(AnnotatedString(sessionLabel)) },
                        contentPadding = PaddingValues(horizontal = 8.dp, vertical = 0.dp),
                    ) {
                        Text("Copy", style = MaterialTheme.typography.labelMedium)
                    }
                }
            }
        }
    }
}

@Composable
private fun ContextLine(usage: ContextUsage) {
    val accent = when (usage.level) {
        CtxLevel.Normal -> MaterialTheme.colorScheme.primary
        CtxLevel.Warn -> MaterialTheme.colorScheme.tertiary
        CtxLevel.Error -> MaterialTheme.colorScheme.error
    }
    Row(
        modifier = Modifier.fillMaxWidth().padding(top = 2.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Text(
            text = "Context",
            style = MaterialTheme.typography.labelSmall,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
        )
        Spacer(Modifier.width(8.dp))
        if (usage.fraction != null) {
            LinearProgressIndicator(
                progress = { usage.fraction },
                color = accent,
                trackColor = MaterialTheme.colorScheme.surface,
                gapSize = 0.dp,
                drawStopIndicator = {},
                modifier = Modifier.weight(1f).height(4.dp).clip(CircleShape),
            )
            Spacer(Modifier.width(8.dp))
        } else {
            Spacer(Modifier.weight(1f))
        }
        Text(
            text = usage.label,
            style = MaterialTheme.typography.labelSmall,
            color = if (usage.level == CtxLevel.Normal) MaterialTheme.colorScheme.onSurfaceVariant else accent,
            maxLines = 1,
        )
    }
}

@Composable
private fun ModelPicker(
    current: String,
    models: List<ModelInfo>,
    onSelect: (String) -> Unit,
    modifier: Modifier = Modifier,
) {
    var open by remember { mutableStateOf(false) }
    Box(modifier = modifier) {
        Text(
            text = current + if (models.isNotEmpty()) " ▾" else "",
            style = MaterialTheme.typography.labelMedium,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
            maxLines = 1,
            overflow = TextOverflow.Ellipsis,
            modifier = Modifier.clickable(enabled = models.isNotEmpty()) { open = true },
        )
        DropdownMenu(expanded = open, onDismissRequest = { open = false }) {
            models.forEach { model ->
                DropdownMenuItem(
                    text = { Text(model.label) },
                    onClick = {
                        open = false
                        onSelect(model.id)
                    },
                )
            }
        }
    }
}

@Composable
private fun PairingRow(onConnect: (String) -> Unit) {
    val context = LocalContext.current
    // QR only, so 1-D barcodes don't misread.
    val scanner = remember {
        GmsBarcodeScanning.getClient(
            context,
            GmsBarcodeScannerOptions.Builder()
                .setBarcodeFormats(Barcode.FORMAT_QR_CODE)
                .build(),
        )
    }
    var code by rememberSaveable { mutableStateOf("") }
    var scanError by remember { mutableStateOf<String?>(null) }

    Column(
        modifier = Modifier
            .fillMaxWidth()
            .padding(8.dp),
    ) {
        Button(
            onClick = {
                scanError = null
                scanner.startScan()
                    .addOnSuccessListener { barcode -> barcode.rawValue?.let { onConnect(it.trim()) } }
                    .addOnCanceledListener { /* user backed out — no-op */ }
                    .addOnFailureListener { e -> scanError = e.message ?: "scan unavailable" }
            },
            modifier = Modifier.fillMaxWidth(),
        ) {
            Text("Scan QR code")
        }
        scanError?.let {
            Text(
                text = "$it — paste the code instead",
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.error,
                modifier = Modifier.padding(top = 4.dp),
            )
        }
        Row(
            modifier = Modifier
                .fillMaxWidth()
                .padding(top = 8.dp),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(8.dp),
        ) {
            OutlinedTextField(
                value = code,
                onValueChange = { code = it },
                label = { Text("…or paste nudge: code") },
                singleLine = true,
                modifier = Modifier.weight(1f),
            )
            Button(onClick = { onConnect(code.trim()) }, enabled = code.isNotBlank()) {
                Text("Connect")
            }
        }
    }
}

@Composable
private fun PermissionPrompt(pending: PendingPermission, onAllow: () -> Unit, onDeny: () -> Unit) {
    Surface(
        color = MaterialTheme.colorScheme.tertiaryContainer,
        shape = RoundedCornerShape(12.dp),
        modifier = Modifier
            .fillMaxWidth()
            .padding(8.dp),
    ) {
        Column(modifier = Modifier.padding(12.dp)) {
            Text("Allow tool: ${pending.toolName}?", style = MaterialTheme.typography.titleSmall)
            if (pending.summary.isNotBlank()) {
                // Bounded so a long command scrolls instead of pushing Allow/Deny off-screen.
                MarkdownText(
                    text = pending.summary,
                    style = MaterialTheme.typography.bodyMedium,
                    modifier = Modifier
                        .padding(top = 4.dp)
                        .heightIn(max = 240.dp)
                        .verticalScroll(rememberScrollState()),
                )
            }
            Row(
                modifier = Modifier
                    .fillMaxWidth()
                    .padding(top = 8.dp),
                horizontalArrangement = Arrangement.spacedBy(8.dp, Alignment.End),
            ) {
                TextButton(onClick = onDeny) { Text("Deny") }
                Button(onClick = onAllow) { Text("Allow") }
            }
        }
    }
}

@Composable
private fun MessageInput(enabled: Boolean, onSend: (String) -> Unit) {
    var msg by rememberSaveable { mutableStateOf("") }
    Row(
        modifier = Modifier
            .fillMaxWidth()
            // The IME inset already spans the nav bar, so union them rather than add.
            .windowInsetsPadding(WindowInsets.navigationBars.union(WindowInsets.ime))
            .padding(8.dp),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(8.dp),
    ) {
        OutlinedTextField(
            value = msg,
            onValueChange = { msg = it },
            label = { Text(if (enabled) "Message" else "Connect to send") },
            enabled = enabled,
            modifier = Modifier.weight(1f),
        )
        Button(
            onClick = {
                onSend(msg)
                msg = ""
            },
            enabled = enabled && msg.isNotBlank(),
        ) {
            Text("Send")
        }
    }
}

@Composable
private fun ChatRow(line: ChatLine) {
    when (line.role) {
        Role.System -> Text(
            text = line.text,
            style = MaterialTheme.typography.bodySmall,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
            textAlign = TextAlign.Center,
            modifier = Modifier.fillMaxWidth().padding(vertical = 2.dp),
        )

        Role.Thinking -> Text(
            text = line.text,
            style = MaterialTheme.typography.bodySmall.copy(fontStyle = FontStyle.Italic),
            color = MaterialTheme.colorScheme.onSurfaceVariant,
            modifier = Modifier.fillMaxWidth().padding(horizontal = 4.dp, vertical = 2.dp),
        )

        Role.User -> Bubble(alignEnd = true, container = MaterialTheme.colorScheme.primaryContainer) {
            if (line.sender != null) {
                Column(modifier = Modifier.padding(10.dp)) {
                    Text(
                        text = line.sender,
                        style = MaterialTheme.typography.labelSmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                    Text(text = line.text)
                }
            } else {
                Text(text = line.text, modifier = Modifier.padding(10.dp))
            }
        }

        Role.Assistant -> Bubble(alignEnd = false, container = MaterialTheme.colorScheme.surfaceVariant) {
            MarkdownText(text = line.text, modifier = Modifier.padding(10.dp))
        }

        Role.ToolCall, Role.ToolResult -> ToolCard(line)
    }
}

@Composable
private fun Bubble(alignEnd: Boolean, container: androidx.compose.ui.graphics.Color, content: @Composable () -> Unit) {
    Box(modifier = Modifier.fillMaxWidth()) {
        Surface(
            color = container,
            shape = RoundedCornerShape(12.dp),
            modifier = Modifier
                .fillMaxWidth(0.92f)
                .align(if (alignEnd) Alignment.CenterEnd else Alignment.CenterStart),
        ) { content() }
    }
}

@Composable
private fun ToolCard(line: ChatLine) {
    val container =
        if (line.isError) MaterialTheme.colorScheme.errorContainer
        else MaterialTheme.colorScheme.secondaryContainer
    val accent =
        if (line.isError) MaterialTheme.colorScheme.error
        else MaterialTheme.colorScheme.onSecondaryContainer
    val label = when {
        line.role == Role.ToolCall -> "🔧 ${line.text}"
        line.isError -> "✗ ${line.text}"
        else -> "✓ ${line.text}"
    }
    Box(modifier = Modifier.fillMaxWidth()) {
        Surface(
            color = container,
            shape = RoundedCornerShape(12.dp),
            modifier = Modifier.fillMaxWidth(0.92f).align(Alignment.CenterStart),
        ) {
            Column(modifier = Modifier.padding(10.dp)) {
                Text(
                    text = label,
                    style = MaterialTheme.typography.labelLarge,
                    color = accent,
                )
                line.body?.let { CollapsibleMono(it) }
            }
        }
    }
}

@Composable
private fun CollapsibleMono(text: String) {
    val lines = remember(text) { text.split("\n") }
    val needsToggle = lines.size > COLLAPSED_LINES || text.length > 240
    var expanded by remember(text) { mutableStateOf(false) }
    val shown = if (!needsToggle || expanded) text else lines.take(COLLAPSED_LINES).joinToString("\n")
    Text(
        text = shown,
        style = MaterialTheme.typography.bodySmall.copy(fontFamily = FontFamily.Monospace),
        modifier = Modifier
            .padding(top = 4.dp)
            .horizontalScroll(rememberScrollState()),
    )
    if (needsToggle) {
        TextButton(
            onClick = { expanded = !expanded },
            contentPadding = PaddingValues(horizontal = 0.dp, vertical = 2.dp),
        ) {
            Text(if (expanded) "Show less" else "Show more", style = MaterialTheme.typography.labelMedium)
        }
    }
}

private const val COLLAPSED_LINES = 4
