package org.deckle.android

import android.Manifest
import android.content.pm.PackageManager
import android.graphics.BitmapFactory
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.camera.core.Camera
import androidx.camera.core.CameraSelector
import androidx.camera.core.ImageAnalysis
import androidx.camera.core.ImageCapture
import androidx.camera.core.ImageCaptureException
import androidx.camera.core.ImageProxy
import androidx.camera.core.Preview
import androidx.camera.lifecycle.ProcessCameraProvider
import androidx.camera.view.PreviewView
import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.CameraAlt
import androidx.compose.material.icons.filled.FlashOff
import androidx.compose.material.icons.filled.FlashOn
import androidx.compose.material3.Button
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.unit.dp
import androidx.compose.ui.viewinterop.AndroidView
import androidx.core.content.ContextCompat
import androidx.lifecycle.compose.LocalLifecycleOwner
import uniffi.deckle_ffi.FfiFrameHint
import uniffi.deckle_ffi.FfiRecoverySession
import uniffi.deckle_ffi.FfiScanOutcome
import uniffi.deckle_ffi.detectFrameHint
import java.io.File
import java.util.concurrent.Executors
import java.util.concurrent.atomic.AtomicLong

/**
 * Full-resolution CameraX capture screen with live Rust fiducial detection
 * (`detectFrameHint`), low-light torch toggle, and direct ingestion into the
 * active [`FfiRecoverySession`].
 */
@Composable
fun CameraScanScreen(
    session: FfiRecoverySession,
    onSheetCaptured: (FfiScanOutcome) -> Unit,
    onError: (String) -> Unit
) {
    val context = LocalContext.current
    val lifecycleOwner = LocalLifecycleOwner.current
    var hasPermission by remember {
        mutableStateOf(
            ContextCompat.checkSelfPermission(context, Manifest.permission.CAMERA) ==
                PackageManager.PERMISSION_GRANTED
        )
    }
    val permLauncher = rememberLauncherForActivityResult(
        ActivityResultContracts.RequestPermission()
    ) { granted -> hasPermission = granted }

    var torchEnabled by remember { mutableStateOf(false) }
    var capturing by remember { mutableStateOf(false) }
    var hint by remember {
        mutableStateOf<FfiFrameHint?>(null)
    }
    var cameraRef by remember { mutableStateOf<Camera?>(null) }
    val imageCapture = remember {
        ImageCapture.Builder()
            .setCaptureMode(ImageCapture.CAPTURE_MODE_MAXIMIZE_QUALITY)
            .build()
    }
    val analysisExecutor = remember { Executors.newSingleThreadExecutor() }
    val lastAnalysisMs = remember { AtomicLong(0L) }

    DisposableEffect(Unit) {
        onDispose { analysisExecutor.shutdown() }
    }

    if (!hasPermission) {
        Column(
            modifier = Modifier
                .fillMaxSize()
                .padding(24.dp),
            verticalArrangement = Arrangement.Center,
            horizontalAlignment = Alignment.CenterHorizontally
        ) {
            Text(
                "Camera permission is required to scan paper sheets directly.",
                style = MaterialTheme.typography.titleMedium
            )
            Spacer(Modifier.height(12.dp))
            Text(
                "Deckle runs 100% offline with zero INTERNET permission — frames never leave your device.",
                style = MaterialTheme.typography.bodyMedium
            )
            Spacer(Modifier.height(16.dp))
            Button(onClick = { permLauncher.launch(Manifest.permission.CAMERA) }) {
                Text("Grant Camera Permission")
            }
        }
        return
    }

    Box(modifier = Modifier.fillMaxSize()) {
        AndroidView(
            modifier = Modifier.fillMaxSize(),
            factory = { ctx ->
                val previewView = PreviewView(ctx)
                val providerFuture = ProcessCameraProvider.getInstance(ctx)
                providerFuture.addListener({
                    val provider = providerFuture.get()
                    val preview = Preview.Builder().build().also {
                        it.surfaceProvider = previewView.surfaceProvider
                    }
                    val analyzer = ImageAnalysis.Builder()
                        .setBackpressureStrategy(ImageAnalysis.STRATEGY_KEEP_ONLY_LATEST)
                        .build()
                        .also { analysis ->
                            analysis.setAnalyzer(analysisExecutor) { proxy ->
                                val now = System.currentTimeMillis()
                                if (now - lastAnalysisMs.get() >= 450L) {
                                    lastAnalysisMs.set(now)
                                    try {
                                        val luma = extractLumaBytes(proxy)
                                        val h = detectFrameHint(
                                            luma,
                                            proxy.width.toUInt(),
                                            proxy.height.toUInt()
                                        )
                                        hint = h
                                    } catch (_: Throwable) {
                                        // Ignore transient preview errors
                                    }
                                }
                                proxy.close()
                            }
                        }
                    try {
                        provider.unbindAll()
                        cameraRef = provider.bindToLifecycle(
                            lifecycleOwner,
                            CameraSelector.DEFAULT_BACK_CAMERA,
                            preview,
                            imageCapture,
                            analyzer
                        )
                    } catch (e: Exception) {
                        onError("Camera init failed: ${e.message}")
                    }
                }, ContextCompat.getMainExecutor(ctx))
                previewView
            }
        )

        // Top live fiducial guidance pill
        Surface(
            modifier = Modifier
                .align(Alignment.TopCenter)
                .padding(16.dp),
            shape = RoundedCornerShape(20.dp),
            color = when {
                hint?.descriptorReadable == true -> Color(0xCC15803D)
                hint?.cornersLocked == true -> Color(0xCCB45309)
                else -> Color(0xCC18181B)
            }
        ) {
            Text(
                text = hint?.message ?: "Frame full sheet so all 4 corners are visible",
                color = Color.White,
                style = MaterialTheme.typography.bodyMedium,
                modifier = Modifier.padding(horizontal = 16.dp, vertical = 8.dp)
            )
        }

        // Bottom capture & torch controls
        Row(
            modifier = Modifier
                .align(Alignment.BottomCenter)
                .fillMaxWidth()
                .background(Color(0x99000000))
                .padding(16.dp),
            horizontalArrangement = Arrangement.SpaceEvenly,
            verticalAlignment = Alignment.CenterVertically
        ) {
            IconButton(
                onClick = {
                    torchEnabled = !torchEnabled
                    cameraRef?.cameraControl?.enableTorch(torchEnabled)
                }
            ) {
                Icon(
                    imageVector = if (torchEnabled) Icons.Default.FlashOn else Icons.Default.FlashOff,
                    contentDescription = "Toggle Torch",
                    tint = Color.White
                )
            }

            Button(
                enabled = !capturing,
                onClick = {
                    capturing = true
                    val tmpFile = File(context.cacheDir, "capture_${System.currentTimeMillis()}.jpg")
                    val opts = ImageCapture.OutputFileOptions.Builder(tmpFile).build()
                    imageCapture.takePicture(
                        opts,
                        analysisExecutor,
                        object : ImageCapture.OnImageSavedCallback {
                            override fun onImageSaved(output: ImageCapture.OutputFileResults) {
                                try {
                                    val bmp = BitmapFactory.decodeFile(tmpFile.absolutePath)
                                        ?: throw IllegalStateException("Failed to decode captured image")
                                    val w = bmp.width
                                    val h = bmp.height
                                    val argb = IntArray(w * h)
                                    bmp.getPixels(argb, 0, w, 0, 0, w, h)
                                    bmp.recycle()
                                    val rgb = ByteArray(w * h * 3)
                                    for (i in argb.indices) {
                                        val px = argb[i]
                                        rgb[i * 3] = ((px shr 16) and 0xFF).toByte()
                                        rgb[i * 3 + 1] = ((px shr 8) and 0xFF).toByte()
                                        rgb[i * 3 + 2] = (px and 0xFF).toByte()
                                    }
                                    val outcome = session.addRgbFrame(rgb, w.toUInt(), h.toUInt())
                                    onSheetCaptured(outcome)
                                } catch (e: Exception) {
                                    onError(e.message ?: "Sheet decode failed — hold flatter and retry")
                                } finally {
                                    tmpFile.delete()
                                    capturing = false
                                }
                            }

                            override fun onError(exc: ImageCaptureException) {
                                tmpFile.delete()
                                capturing = false
                                onError("Camera capture failed: ${exc.message}")
                            }
                        }
                    )
                }
            ) {
                Icon(Icons.Default.CameraAlt, contentDescription = null)
                Text(if (capturing) " Decoding..." else " Capture Sheet")
            }
        }
    }
}

private fun extractLumaBytes(proxy: ImageProxy): ByteArray {
    val plane = proxy.planes[0]
    val buf = plane.buffer
    val rowStride = plane.rowStride
    val w = proxy.width
    val h = proxy.height
    val out = ByteArray(w * h)
    if (rowStride == w) {
        buf.get(out, 0, w * h)
    } else {
        val rowBuf = ByteArray(rowStride)
        for (y in 0 until h) {
            buf.position(y * rowStride)
            val read = minOf(rowStride, buf.remaining())
            buf.get(rowBuf, 0, read)
            System.arraycopy(rowBuf, 0, out, y * w, w)
        }
    }
    return out
}
