package org.deckle.android

import android.content.Context
import android.net.Uri
import android.os.Bundle
import android.print.PrintAttributes
import android.print.PrintManager
import android.provider.OpenableColumns
import androidx.activity.ComponentActivity
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.compose.setContent
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.Book
import androidx.compose.material.icons.filled.CameraAlt
import androidx.compose.material.icons.filled.FolderOpen
import androidx.compose.material.icons.filled.Print
import androidx.compose.material3.AssistChip
import androidx.compose.material3.Button
import androidx.compose.material3.Card
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.NavigationBar
import androidx.compose.material3.NavigationBarItem
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Scaffold
import androidx.compose.material3.SnackbarHost
import androidx.compose.material3.SnackbarHostState
import androidx.compose.material3.Text
import androidx.compose.material3.TopAppBar
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.input.PasswordVisualTransformation
import androidx.compose.ui.unit.dp
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import uniffi.deckle_ffi.FfiEncodeConfig
import uniffi.deckle_ffi.FfiEncodeResult
import uniffi.deckle_ffi.FfiEstimate
import uniffi.deckle_ffi.FfiFileInput
import uniffi.deckle_ffi.FfiRecoverySession
import uniffi.deckle_ffi.decodeIndexPngBytes
import uniffi.deckle_ffi.encodeArchiveToDir
import uniffi.deckle_ffi.estimateArchive
import uniffi.deckle_ffi.parseIndexQrTiles
import java.io.File

class MainActivity : ComponentActivity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        setContent {
            MaterialTheme {
                DeckleAndroidApp()
            }
        }
    }
}

@OptIn(ExperimentalMaterial3Api::class, ExperimentalLayoutApi::class)
@Composable
fun DeckleAndroidApp() {
    val context = LocalContext.current
    val scope = rememberCoroutineScope()
    val snackbar = remember { SnackbarHostState() }

    var selectedTab by remember { mutableIntStateOf(0) }
    var session by remember { mutableStateOf(FfiRecoverySession()) }
    var status by remember { mutableStateOf(session.status()) }
    var recoverPassphrase by remember { mutableStateOf("") }
    var recoveredFiles by remember { mutableStateOf<List<Pair<String, Int>>>(emptyList()) }

    // Index Lookup tab state
    var loadedIndex by remember { mutableStateOf<ArchiveIndexUi?>(null) }
    var indexFilter by remember { mutableStateOf("") }
    var qrInputText by remember { mutableStateOf("") }

    // Encode & Print tab state
    var selectedFiles by remember { mutableStateOf<List<FfiFileInput>>(emptyList()) }
    var archiveTitle by remember { mutableStateOf("Mobile Paper Backup") }
    var encodePassphrase by remember { mutableStateOf("") }
    var encodeEstimate by remember { mutableStateOf<FfiEstimate?>(null) }
    var encodeResult by remember { mutableStateOf<FfiEncodeResult?>(null) }
    var inkMode by remember { mutableStateOf("k") }

    fun showMsg(msg: String) {
        scope.launch { snackbar.showSnackbar(msg) }
    }

    val importPngLauncher = rememberLauncherForActivityResult(
        ActivityResultContracts.OpenMultipleDocuments()
    ) { uris: List<Uri> ->
        if (uris.isEmpty()) return@rememberLauncherForActivityResult
        scope.launch {
            var okCount = 0
            var errCount = 0
            withContext(Dispatchers.IO) {
                for (uri in uris) {
                    val bytes = context.contentResolver.openInputStream(uri)?.use { it.readBytes() }
                    if (bytes != null) {
                        try {
                            session.addPngBytes(bytes)
                            okCount++
                        } catch (_: Exception) {
                            errCount++
                        }
                    }
                }
            }
            status = session.status()
            showMsg("Imported $okCount sheet(s)" + if (errCount > 0) " ($errCount failed)" else "")
        }
    }

    val importIndexLauncher = rememberLauncherForActivityResult(
        ActivityResultContracts.OpenDocument()
    ) { uri: Uri? ->
        if (uri == null) return@rememberLauncherForActivityResult
        scope.launch {
            try {
                val json = withContext(Dispatchers.IO) {
                    val bytes = context.contentResolver.openInputStream(uri)?.use { it.readBytes() }
                        ?: throw IllegalStateException("Cannot read selected file")
                    val name = queryFileName(context, uri).lowercase()
                    if (name.endsWith(".json")) {
                        String(bytes, Charsets.UTF_8)
                    } else {
                        decodeIndexPngBytes(bytes)
                    }
                }
                loadedIndex = ArchiveIndexUi.fromJson(json)
                showMsg("Loaded Index: ${loadedIndex?.title}")
            } catch (e: Exception) {
                showMsg("Index load failed: ${e.message}")
            }
        }
    }

    val pickEncodeFilesLauncher = rememberLauncherForActivityResult(
        ActivityResultContracts.OpenMultipleDocuments()
    ) { uris: List<Uri> ->
        if (uris.isEmpty()) return@rememberLauncherForActivityResult
        scope.launch {
            val loaded = withContext(Dispatchers.IO) {
                uris.mapNotNull { uri ->
                    val data = context.contentResolver.openInputStream(uri)?.use { it.readBytes() }
                        ?: return@mapNotNull null
                    FfiFileInput(name = queryFileName(context, uri), data = data)
                }
            }
            selectedFiles = loaded
            if (loaded.isNotEmpty()) {
                try {
                    encodeEstimate = withContext(Dispatchers.IO) {
                        estimateArchive(defaultMobileConfig(archiveTitle, inkMode), loaded)
                    }
                } catch (e: Exception) {
                    showMsg("Estimate error: ${e.message}")
                }
            }
        }
    }

    Scaffold(
        topBar = {
            TopAppBar(
                title = { Text("Deckle (Offline)") }
            )
        },
        snackbarHost = { SnackbarHost(snackbar) },
        bottomBar = {
            NavigationBar {
                NavigationBarItem(
                    selected = selectedTab == 0,
                    onClick = { selectedTab = 0 },
                    icon = { Icon(Icons.Default.CameraAlt, contentDescription = "Scan") },
                    label = { Text("Camera") }
                )
                NavigationBarItem(
                    selected = selectedTab == 1,
                    onClick = { selectedTab = 1 },
                    icon = { Icon(Icons.Default.FolderOpen, contentDescription = "Recover") },
                    label = { Text("Recover") }
                )
                NavigationBarItem(
                    selected = selectedTab == 2,
                    onClick = { selectedTab = 2 },
                    icon = { Icon(Icons.Default.Book, contentDescription = "Index") },
                    label = { Text("Index") }
                )
                NavigationBarItem(
                    selected = selectedTab == 3,
                    onClick = { selectedTab = 3 },
                    icon = { Icon(Icons.Default.Print, contentDescription = "Encode") },
                    label = { Text("Encode") }
                )
            }
        }
    ) { innerPadding ->
        Column(
            modifier = Modifier
                .fillMaxSize()
                .padding(innerPadding)
        ) {
            when (selectedTab) {
                0 -> {
                    CameraScanScreen(
                        session = session,
                        onSheetCaptured = { outcome ->
                            status = session.status()
                            val msg = if (outcome.kind == "index_loaded") {
                                "Index loaded: ${outcome.title ?: "Archive"} (${outcome.pageCount} sheets)"
                            } else {
                                "Captured Sheet ${outcome.page}/${outcome.pageCount} (margin ${(outcome.worstMargin * 100).toInt()}%)"
                            }
                            showMsg(msg)
                        },
                        onError = { err -> showMsg(err) }
                    )
                }

                1 -> {
                    LazyColumn(
                        modifier = Modifier
                            .fillMaxSize()
                            .padding(16.dp),
                        verticalArrangement = Arrangement.spacedBy(12.dp)
                    ) {
                        item {
                            Card(modifier = Modifier.fillMaxWidth()) {
                                Column(modifier = Modifier.padding(16.dp)) {
                                    Text(
                                        "Active Recovery Session",
                                        style = MaterialTheme.typography.titleMedium
                                    )
                                    Spacer(Modifier.height(6.dp))
                                    Text("Document: ${status.docUuid?.take(8) ?: "Waiting for scan"}")
                                    Text("Sheets: ${status.pagesSeen.size} / ${status.pagesExpected}")
                                    Text(
                                        "Blocks: ${status.dataBlocksHave}/${status.dataBlocksTotal} (+${status.parityBlocksHave} parity)"
                                    )
                                    Text(
                                        "Ready to Reconstruct: ${if (status.canReconstruct) "YES" else "Need more sheets"}"
                                    )
                                    if (status.pagesExpected > 0u) {
                                        Spacer(Modifier.height(8.dp))
                                        FlowRow(horizontalArrangement = Arrangement.spacedBy(6.dp)) {
                                            for (p in 1..status.pagesExpected.toInt()) {
                                                val seen = status.pagesSeen.contains(p.toUInt())
                                                AssistChip(
                                                    onClick = {},
                                                    label = { Text(if (seen) "S$p ✓" else "S$p") }
                                                )
                                            }
                                        }
                                    }
                                    Spacer(Modifier.height(10.dp))
                                    Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                                        Button(
                                            onClick = { importPngLauncher.launch(arrayOf("image/png")) }
                                        ) {
                                            Text("Import PNG Scans")
                                        }
                                        OutlinedButton(
                                            onClick = {
                                                session = FfiRecoverySession()
                                                status = session.status()
                                                recoveredFiles = emptyList()
                                            }
                                        ) {
                                            Text("Reset")
                                        }
                                    }
                                }
                            }
                        }

                        if (status.encrypted) {
                            item {
                                OutlinedTextField(
                                    value = recoverPassphrase,
                                    onValueChange = { recoverPassphrase = it },
                                    label = { Text("age-scrypt Passphrase") },
                                    visualTransformation = PasswordVisualTransformation(),
                                    modifier = Modifier.fillMaxWidth()
                                )
                            }
                        }

                        item {
                            Button(
                                enabled = status.canReconstruct,
                                modifier = Modifier.fillMaxWidth(),
                                onClick = {
                                    scope.launch {
                                        try {
                                            val rec = withContext(Dispatchers.IO) {
                                                session.finish(recoverPassphrase.ifBlank { null })
                                            }
                                            val outDir = File(context.getExternalFilesDir(null), "recovered")
                                            outDir.mkdirs()
                                            withContext(Dispatchers.IO) {
                                                for (f in rec.files) {
                                                    val target = File(outDir, f.name)
                                                    target.parentFile?.mkdirs()
                                                    target.writeBytes(f.data)
                                                }
                                            }
                                            recoveredFiles = rec.files.map { it.name to it.data.size }
                                            showMsg("Recovered ${rec.files.size} file(s) (${rec.marginBand}) to ${outDir.name}/")
                                        } catch (e: Exception) {
                                            showMsg("Recovery failed: ${e.message}")
                                        }
                                    }
                                }
                            ) {
                                Text("Reconstruct & Verify SHA-256")
                            }
                        }

                        items(recoveredFiles) { (name, sz) ->
                            Text("• $name (${formatBytes(sz.toLong())})")
                        }
                    }
                }

                2 -> {
                    LazyColumn(
                        modifier = Modifier
                            .fillMaxSize()
                            .padding(16.dp),
                        verticalArrangement = Arrangement.spacedBy(12.dp)
                    ) {
                        item {
                            Card(modifier = Modifier.fillMaxWidth()) {
                                Column(modifier = Modifier.padding(16.dp)) {
                                    Text(
                                        "Offline Binder Index Lookup (DKLI1)",
                                        style = MaterialTheme.typography.titleMedium
                                    )
                                    Spacer(Modifier.height(8.dp))
                                    Button(
                                        onClick = {
                                            importIndexLauncher.launch(
                                                arrayOf("application/json", "image/png")
                                            )
                                        }
                                    ) {
                                        Text("Open Index Sheet PNG or index.json")
                                    }
                                    Spacer(Modifier.height(8.dp))
                                    OutlinedTextField(
                                        value = qrInputText,
                                        onValueChange = { qrInputText = it },
                                        label = { Text("Or paste DKLI1:... QR string") },
                                        modifier = Modifier.fillMaxWidth()
                                    )
                                    Spacer(Modifier.height(6.dp))
                                    OutlinedButton(
                                        onClick = {
                                            try {
                                                val json = parseIndexQrTiles(
                                                    qrInputText.lines().filter { it.isNotBlank() }
                                                )
                                                loadedIndex = ArchiveIndexUi.fromJson(json)
                                                showMsg("Decoded Index QR!")
                                            } catch (e: Exception) {
                                                showMsg("QR decode failed: ${e.message}")
                                            }
                                        }
                                    ) {
                                        Text("Decode DKLI1 QR")
                                    }
                                }
                            }
                        }

                        loadedIndex?.let { idx ->
                            item {
                                Card(modifier = Modifier.fillMaxWidth()) {
                                    Column(modifier = Modifier.padding(16.dp)) {
                                        Text(idx.title, style = MaterialTheme.typography.titleMedium)
                                        Text("DOC ${idx.docUuid.take(12)} · ${idx.dataSheets} sheets · ${idx.ink.uppercase()} (${idx.archivalClass})")
                                        Text("Loss tolerance: any ${idx.sheetLossTolerance} sheets · Encryption: ${idx.encryption}")
                                        if (idx.redacted) {
                                            Spacer(Modifier.height(6.dp))
                                            Text("Filenames redacted (${idx.fileCount} files, ${formatBytes(idx.totalInputBytes)})")
                                        } else {
                                            Spacer(Modifier.height(8.dp))
                                            OutlinedTextField(
                                                value = indexFilter,
                                                onValueChange = { indexFilter = it },
                                                label = { Text("Search filenames or SHA-256") },
                                                modifier = Modifier.fillMaxWidth()
                                            )
                                        }
                                    }
                                }
                            }
                            if (!idx.redacted) {
                                val filtered = idx.files.filter {
                                    indexFilter.isBlank() ||
                                        it.path.contains(indexFilter, ignoreCase = true) ||
                                        it.sha256.contains(indexFilter, ignoreCase = true)
                                }
                                items(filtered) { f ->
                                    Card(modifier = Modifier.fillMaxWidth()) {
                                        Column(modifier = Modifier.padding(12.dp)) {
                                            Text(f.path, style = MaterialTheme.typography.bodyLarge)
                                            val span = f.sheetRange?.let { "Sheets ${it.first}–${it.second}" }
                                                ?: "Whole archive (${idx.compression})"
                                            Text("${formatBytes(f.bytes)} · $span · SHA ${f.sha256.take(12)}")
                                        }
                                    }
                                }
                            }
                        }
                    }
                }

                3 -> {
                    LazyColumn(
                        modifier = Modifier
                            .fillMaxSize()
                            .padding(16.dp),
                        verticalArrangement = Arrangement.spacedBy(12.dp)
                    ) {
                        item {
                            Card(modifier = Modifier.fillMaxWidth()) {
                                Column(modifier = Modifier.padding(16.dp)) {
                                    Text(
                                        "Encode & Mobile Print",
                                        style = MaterialTheme.typography.titleMedium
                                    )
                                    Spacer(Modifier.height(8.dp))
                                    OutlinedTextField(
                                        value = archiveTitle,
                                        onValueChange = { archiveTitle = it },
                                        label = { Text("Archive Title") },
                                        modifier = Modifier.fillMaxWidth()
                                    )
                                    Spacer(Modifier.height(8.dp))
                                    OutlinedTextField(
                                        value = encodePassphrase,
                                        onValueChange = { encodePassphrase = it },
                                        label = { Text("Optional age-scrypt Passphrase") },
                                        visualTransformation = PasswordVisualTransformation(),
                                        modifier = Modifier.fillMaxWidth()
                                    )
                                    Spacer(Modifier.height(8.dp))
                                    Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                                        AssistChip(
                                            onClick = { inkMode = "k" },
                                            label = { Text(if (inkMode == "k") "✓ Black (K)" else "Black (K)") }
                                        )
                                        AssistChip(
                                            onClick = { inkMode = "cm" },
                                            label = { Text(if (inkMode == "cm") "✓ 2x CM" else "2x CM") }
                                        )
                                    }
                                    Spacer(Modifier.height(8.dp))
                                    Button(
                                        onClick = { pickEncodeFilesLauncher.launch(arrayOf("*/*")) }
                                    ) {
                                        Text("Select Files (${selectedFiles.size})")
                                    }
                                    encodeEstimate?.let { est ->
                                        Spacer(Modifier.height(8.dp))
                                        Text(
                                            "Plan: ${est.totalSheets} data sheets (${est.dataSheets} data + ${est.paritySheets} parity) · survives any ${est.sheetLossTolerance} lost"
                                        )
                                    }
                                    Spacer(Modifier.height(10.dp))
                                    Button(
                                        enabled = selectedFiles.isNotEmpty(),
                                        modifier = Modifier.fillMaxWidth(),
                                        onClick = {
                                            scope.launch {
                                                try {
                                                    val outDir = File(context.cacheDir, "encode_${System.currentTimeMillis()}")
                                                    val res = withContext(Dispatchers.IO) {
                                                        encodeArchiveToDir(
                                                            defaultMobileConfig(archiveTitle, inkMode),
                                                            selectedFiles,
                                                            encodePassphrase.ifBlank { null },
                                                            outDir.absolutePath
                                                        )
                                                    }
                                                    encodeResult = res
                                                    showMsg("Generated archive.pdf (${res.indexPages} index + ${res.dataPages} data + ${res.bootstrapPages} bootstrap)")
                                                } catch (e: Exception) {
                                                    showMsg("Encode failed: ${e.message}")
                                                }
                                            }
                                        }
                                    ) {
                                        Text("Generate archive.pdf & Index Sheet")
                                    }

                                    encodeResult?.let { res ->
                                        Spacer(Modifier.height(8.dp))
                                        OutlinedButton(
                                            modifier = Modifier.fillMaxWidth(),
                                            onClick = {
                                                val pm = context.getSystemService(Context.PRINT_SERVICE) as PrintManager
                                                val total = (res.indexPages + res.dataPages + res.bootstrapPages).toInt()
                                                val adapter = DecklePrintDocumentAdapter(
                                                    File(res.pdfPath),
                                                    archiveTitle,
                                                    total
                                                )
                                                val attrs = PrintAttributes.Builder()
                                                    .setMediaSize(PrintAttributes.MediaSize.ISO_A4)
                                                    .setColorMode(
                                                        if (inkMode == "k") PrintAttributes.COLOR_MODE_MONOCHROME
                                                        else PrintAttributes.COLOR_MODE_COLOR
                                                    )
                                                    .setDuplexMode(PrintAttributes.DUPLEX_MODE_NONE)
                                                    .build()
                                                pm.print(archiveTitle, adapter, attrs)
                                            }
                                        ) {
                                            Text("Print via Android PrintManager / Mopria")
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

private fun defaultMobileConfig(title: String, inkMode: String): FfiEncodeConfig {
    return FfiEncodeConfig(
        paper = "A4",
        landscape = false,
        marginMm = 12.7,
        cellUm = 254u,
        renderDpi = 600u,
        ecc = "Q",
        parityRatio = 0.20,
        compression = "auto",
        inkPlanes = inkMode,
        formatVersion = 2u.toUByte(),
        includeBootstrap = true,
        emitIndex = true,
        title = title.ifBlank { null },
        redactIndex = false,
        batchSize = 25u
    )
}

private fun queryFileName(context: Context, uri: Uri): String {
    context.contentResolver.query(uri, null, null, null, null)?.use { cursor ->
        val idx = cursor.getColumnIndex(OpenableColumns.DISPLAY_NAME)
        if (idx >= 0 && cursor.moveToFirst()) {
            return cursor.getString(idx)
        }
    }
    return uri.lastPathSegment?.substringAfterLast('/') ?: "file.bin"
}
